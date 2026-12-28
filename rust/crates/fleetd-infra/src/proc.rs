//! Process and thread inspection and lifecycle primitives: procfs/pidfd on Linux, `libproc`/POSIX on macOS.
//! Each optional reader answers `None` where the OS does not expose the counter (e.g. a kernel without schedstats,
//! or per-thread `rchar` on macOS): a cost the reader cannot take is UNKNOWN, never zero.

use std::collections::{HashSet, VecDeque};
use std::io;
#[cfg(target_os = "macos")]
use std::mem::{size_of, zeroed};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr;
use std::time::Duration;

/// XNU `<sys/proc_info.h>` flavor: `struct proc_threadinfo` keyed by the 64-bit unique thread ID
/// returned by `pthread_threadid_np(3)`.
#[cfg(target_os = "macos")]
const PROC_PIDTHREADID64INFO: libc::c_int = 15;

pub const DELETED: &str = " (deleted)";

/// A program's path as a person can run it: the kernel's name for it without [`DELETED`].
pub fn strip_deleted(exe: &str) -> &str {
    exe.strip_suffix(DELETED).unwrap_or(exe)
}

/// Whether this program started `pid`.
pub fn is_own_child(pid: &str) -> bool {
    pid.parse().ok().and_then(process_comm_and_ppid).is_some_and(|(_, parent)| parent == std::process::id())
}

/// Whether `held`, an entry of `pid`'s open files that named `target` just now, is but the copy that a child of this program
/// carries of our own open file while it is being started: it has not run its own program yet, or it became that since and the
/// copy is gone. What a child was handed as input and output, and the folder it starts in, are its own. What does not read
/// is no such copy.
pub fn is_own_copy(pid: &str, held: &Path, target: &Path) -> bool {
    let fd = held.file_name().and_then(|n| n.to_str()?.parse::<u32>().ok());
    if fd.is_none_or(|fd| fd <= 2) || !is_own_child(pid) {
        return false;
    }
    let starting = still_starting(pid);
    match std::fs::read_link(held) {
        Ok(now) => starting || now != target,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// The kernel's own word that a process was forked and has run no program since (PF_FORKNOEXEC in the flags of its stat).
fn still_starting(pid: &str) -> bool {
    const FORKED_NO_PROGRAM: u64 = 0x40;
    let stat = crate::fs::read_regular(&Path::new("/proc").join(pid).join("stat")).unwrap_or_default();
    let after_name = stat.iter().rposition(|b| *b == b')').map_or(&[][..], |at| &stat[at + 1..]);
    String::from_utf8_lossy(after_name).split_whitespace().nth(6).and_then(|f| f.parse::<u64>().ok()).is_some_and(|f| f & FORKED_NO_PROGRAM != 0)
}

/// The path this program was started from, whatever stands there now: a release or a rebuild swaps the file under a front
/// that runs on, and the kernel then calls it "<path> (deleted)", a name nothing can start.
pub fn own_exe() -> io::Result<PathBuf> {
    std::env::current_exe().map(|p| PathBuf::from(strip_deleted(&p.to_string_lossy())))
}

/// This program's path for a client to start (the `exec` of a front's answer): links followed, and the file is there. Else
/// why not, in words for the person who asked.
pub fn own_program() -> Result<String, String> {
    program_at(own_exe().map_err(|e| format!("this fleetd's own path does not read: {e}"))?)
}

fn program_at(path: PathBuf) -> Result<String, String> {
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    if !path.is_file() {
        return Err(format!("this fleetd's binary is gone from {} (removed while it runs)", path.display()));
    }
    path.into_os_string().into_string().map_err(|p| format!("this fleetd's path is not valid UTF-8: {}", p.to_string_lossy()))
}

#[cfg(test)]
mod own_program_tests {
    use super::{own_exe, own_program, program_at, strip_deleted};

    #[test]
    fn a_replaced_program_is_named_by_the_path_a_person_can_run_and_a_removed_one_says_so() {
        assert_eq!(strip_deleted("/rel/bin/fleetd (deleted)"), "/rel/bin/fleetd");
        assert_eq!(strip_deleted("/rel/bin/fleetd"), "/rel/bin/fleetd");
        let here = own_exe().unwrap().canonicalize().unwrap();
        assert_eq!(own_program().unwrap(), here.to_str().unwrap());
        let gone = here.with_file_name("no-such-fleetd");
        assert_eq!(program_at(gone.clone()).unwrap_err(), format!("this fleetd's binary is gone from {} (removed while it runs)", gone.display()));
    }
}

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

/// Measure live processes and extra OS threads in the process tree rooted at `root_pid`, reading `proc_root` (`/proc`; a test names a tree of its own).
pub fn process_tree_births_in(proc_root: &Path, root_pid: u32) -> Option<ProcessTreeBirths> {
    #[cfg(target_os = "macos")]
    if proc_root == Path::new("/proc") {
        return process_tree_births_macos(root_pid);
    }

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

/// Snapshot only this parent's children. Verify parentage and identity before acting on a PID.
#[cfg(target_os = "linux")]
pub fn children_of(pid: u32) -> Vec<u32> {
    direct_children(Path::new("/proc"), pid)
}

/// Snapshot only this parent's children (`proc_listchildpids`). Verify parentage and identity before acting on a PID.
#[cfg(target_os = "macos")]
pub fn children_of(pid: u32) -> Vec<u32> {
    direct_children_macos(pid)
}

/// Direct children the kernel still lists under this process (`<proc_root>/<pid>/task/<tid>/children`).
pub fn direct_children(proc_root: &Path, pid: u32) -> Vec<u32> {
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

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn direct_children_macos(pid: u32) -> Vec<u32> {
    let Ok(ppid) = libc::pid_t::try_from(pid) else {
        return Vec::new();
    };
    if ppid <= 0 {
        return Vec::new();
    }
    // SAFETY: proc_listchildpids(ppid, NULL, 0) queries the current child PID count without writing memory.
    let cap = unsafe { libc::proc_listchildpids(ppid, ptr::null_mut(), 0) };
    if cap <= 0 {
        return Vec::new();
    }
    let mut cap_usize = (cap as usize).saturating_add(16);
    for attempt in 0..4 {
        let Some(byte_len) = cap_usize
            .checked_mul(size_of::<libc::pid_t>())
            .and_then(|n| libc::c_int::try_from(n).ok())
        else {
            break;
        };
        let mut buf: Vec<libc::pid_t> = vec![0; cap_usize];
        // SAFETY: buf holds cap_usize writable pid_t elements, exactly byte_len bytes; proc_listchildpids
        // returns the number of pid_t elements written (or <= 0 on error/empty).
        let n = unsafe { libc::proc_listchildpids(ppid, buf.as_mut_ptr().cast(), byte_len) };
        if n <= 0 {
            return Vec::new();
        }
        let count = (n as usize).min(buf.len());
        if count == buf.len() && attempt < 3 {
            cap_usize = cap_usize.saturating_mul(2);
            continue;
        }
        let mut kids: Vec<u32> = buf[..count]
            .iter()
            .filter_map(|&p| u32::try_from(p).ok().filter(|&p| p > 0))
            .collect();
        kids.sort_unstable();
        kids.dedup();
        return kids;
    }
    Vec::new()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_macos_task_threads(pid: u32, stats_read: &mut u64) -> Option<u64> {
    let raw_pid = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0)?;
    // SAFETY: proc_taskallinfo is plain C data and zero-initializable; proc_pidinfo writes into the live struct.
    let mut info: libc::proc_taskallinfo = unsafe { zeroed() };
    let expected = size_of::<libc::proc_taskallinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTASKALLINFO,
            0,
            (&mut info as *mut libc::proc_taskallinfo).cast(),
            expected,
        )
    };
    if rc != expected || info.pbsd.pbi_pid != pid {
        return None;
    }
    *stats_read += 1;
    Some(u64::try_from(info.ptinfo.pti_threadnum).unwrap_or(1).max(1))
}

#[cfg(target_os = "macos")]
fn process_tree_births_macos(root_pid: u32) -> Option<ProcessTreeBirths> {
    let mut stats_read = 0u64;
    let root_threads = read_macos_task_threads(root_pid, &mut stats_read)?;

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    seen.insert(root_pid);
    queue.push_back((root_pid, root_threads));

    let mut processes = 0u64;
    let mut threads = 0u64;
    while let Some((pid, num_threads)) = queue.pop_front() {
        processes = processes.saturating_add(1);
        threads = threads.saturating_add(num_threads.saturating_sub(1));
        for kid in direct_children_macos(pid) {
            if !seen.insert(kid) {
                continue;
            }
            let Some(kid_threads) = read_macos_task_threads(kid, &mut stats_read) else {
                continue;
            };
            queue.push_back((kid, kid_threads));
        }
    }
    Some(ProcessTreeBirths { processes, threads, stats_read })
}

/// The calling thread's kernel id (gettid from `/proc/thread-self` on Linux; `pthread_threadid_np` on macOS).
#[cfg(target_os = "linux")]
pub fn thread_id() -> Option<u32> {
    std::fs::read_link("/proc/thread-self")
        .ok()?
        .file_name()?
        .to_str()?
        .parse()
        .ok()
}

/// The calling thread's kernel id (`pthread_threadid_np` on macOS; `None` if it fails or exceeds `u32`).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn thread_id() -> Option<u32> {
    let mut tid: u64 = 0;
    // SAFETY: pthread_self() returns the calling thread handle; tid is a live writable u64.
    if unsafe { libc::pthread_threadid_np(libc::pthread_self(), &mut tid) } != 0 {
        return None;
    }
    u32::try_from(tid).ok()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn thread_label() -> Option<String> {
    let current = std::thread::current();
    let name = current.name().unwrap_or("thread");
    Some(format!("{name}#{}", thread_id()?))
}

/// No kernel thread id off Linux/macOS: unknown is `None`, never a guess.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn thread_label() -> Option<String> {
    None
}

/// CPU time the calling thread has run (its schedstat's first field on Linux; `CLOCK_THREAD_CPUTIME_ID` on macOS).
#[cfg(target_os = "linux")]
pub fn thread_cpu() -> Option<Duration> {
    schedstat(Path::new("/proc/thread-self/schedstat"))
}

/// CPU time the calling thread has run (`CLOCK_THREAD_CPUTIME_ID`).
#[cfg(target_os = "macos")]
pub use crate::time::thread_cpu;

/// CPU time thread `tid` of this process has run.
#[cfg(target_os = "linux")]
pub fn task_cpu(tid: u32) -> Option<Duration> {
    schedstat(
        &Path::new("/proc/self/task")
            .join(tid.to_string())
            .join("schedstat"),
    )
}

/// CPU time thread `tid` of this process has run (`PROC_PIDTHREADID64INFO`, nanoseconds in XNU).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn task_cpu(tid: u32) -> Option<Duration> {
    // SAFETY: proc_threadinfo is plain C data and zero-initializable; proc_pidinfo writes into the live struct.
    let mut info: libc::proc_threadinfo = unsafe { zeroed() };
    let expected = size_of::<libc::proc_threadinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            PROC_PIDTHREADID64INFO,
            u64::from(tid),
            (&mut info as *mut libc::proc_threadinfo).cast(),
            expected,
        )
    };
    if rc != expected {
        return None;
    }
    Some(Duration::from_nanos(
        info.pth_user_time.saturating_add(info.pth_system_time),
    ))
}

/// Bytes the calling thread has read from files, pipes and sockets alike (its io record's rchar): counts copies too (rchar).
#[cfg(target_os = "linux")]
pub fn thread_read_bytes() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    io_counter(&text, "rchar:")
}

/// Bytes the calling thread has read: macOS exposes no per-thread rchar counter, so unknown is `None`, never 0.
#[cfg(target_os = "macos")]
pub fn thread_read_bytes() -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
pub fn thread_read_mark() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    Some((io_counter(&text, "rchar:")?, text.len() as u64))
}

/// No per-thread rchar counter off Linux: unknown is `None`, never 0.
#[cfg(not(target_os = "linux"))]
pub fn thread_read_mark() -> Option<(u64, u64)> {
    None
}

/// The rchar delta since `mark` ([`thread_read_mark`]), saturating; `None` when either end could not read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn thread_read_delta(mark: Option<(u64, u64)>) -> Option<u64> {
    let (before, own) = mark?;
    thread_read_bytes().map(|after| after.saturating_sub(before.saturating_add(own)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn thread_read_delta(_mark: Option<(u64, u64)>) -> Option<u64> {
    None
}

/// One `/proc/thread-self/io` read: the calling thread's rchar and wchar, plus the read's own size in bytes
/// (the kernel charges that read to the NEXT snapshot's rchar, see [`thread_read_mark`]).
#[derive(Clone, Copy, Debug)]
pub struct ThreadIo {
    rchar: u64,
    wchar: u64,
    own: u64,
}

/// [`thread_read_mark`] with the write counter beside the read one, from the same single file read: no extra syscall.
/// `None` where procfs cannot say (never a zero).
#[cfg(target_os = "linux")]
pub fn thread_io_mark() -> Option<ThreadIo> {
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    Some(ThreadIo { rchar: io_counter(&text, "rchar:")?, wchar: io_counter(&text, "wchar:")?, own: text.len() as u64 })
}

/// No per-thread io counters off Linux: unknown is `None`, never 0.
#[cfg(not(target_os = "linux"))]
pub fn thread_io_mark() -> Option<ThreadIo> {
    None
}

/// The `(rchar, wchar)` delta since `mark` ([`thread_io_mark`]), saturating, the mark's own read left out of the
/// rchar; `None` when either end could not read. A `/proc` read adds nothing to wchar.
pub fn thread_io_delta(mark: Option<ThreadIo>) -> Option<(u64, u64)> {
    let before = mark?;
    let after = thread_io_mark()?;
    Some((after.rchar.saturating_sub(before.rchar.saturating_add(before.own)), after.wchar.saturating_sub(before.wchar)))
}

/// What one `/proc/<pid>/io` record says went to and from the DISK: `(read_bytes, write_bytes - cancelled_write_bytes)`,
/// each None where its line does not read. `rchar` and `wchar` count every byte a call moved, so a copy out of the page
/// cache, /dev/shm, a pipe or a socket counts like the disk; these two do not.
pub fn disk_io(text: &str) -> (Option<u64>, Option<u64>) {
    let cancelled = io_counter(text, "cancelled_write_bytes:").unwrap_or(0);
    (io_counter(text, "read_bytes:"), io_counter(text, "write_bytes:").map(|w| w.saturating_sub(cancelled)))
}

pub(crate) fn io_counter(text: &str, field: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(field))?.trim().parse().ok()
}

/// The pids of the processes this one started and has not reaped, from the kernel's own list
/// (`/proc/self/task/<tid>/children` on Linux; `proc_listchildpids` on macOS), sorted.
#[cfg(target_os = "linux")]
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

/// The pids of the processes this one started and has not reaped (`proc_listchildpids`), sorted.
#[cfg(target_os = "macos")]
pub fn children() -> Vec<u32> {
    direct_children_macos(std::process::id())
}

/// Query ESTABLISHED TCP `(remote_port, socket_inode)` pairs in the current Linux network namespace via
/// `NETLINK_SOCK_DIAG` (`SOCK_DIAG_BY_FAMILY`), avoiding full `/proc/<pid>/net/{tcp,tcp6}` text dumps
/// (which carry thousands of TIME_WAIT/LISTEN entries and burn hundreds of KiB of `rchar` per read).
/// Returns `None` if the kernel does not support `NETLINK_SOCK_DIAG` or any syscall/parse check fails,
/// so callers fall back cleanly to procfs.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn established_tcp_sockets() -> Option<Vec<(u16, u64)>> {
    const NETLINK_SOCK_DIAG: libc::c_int = 4;
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const NLM_F_REQUEST: u16 = 0x01;
    const NLM_F_DUMP: u16 = 0x300;
    const NLMSG_ERROR: u16 = 2;
    const NLMSG_DONE: u16 = 3;
    const TCP_ESTABLISHED: u8 = 1;
    const NLMSG_HDR_LEN: usize = 16;
    const INET_DIAG_REQ_V2_LEN: usize = 56;
    const INET_DIAG_MSG_LEN: usize = 72;
    const MAX_RECVS_PER_FAMILY: usize = 1024;

    // SAFETY: socket() with valid constants returns a new fd or -1.
    let raw_fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, NETLINK_SOCK_DIAG) };
    if raw_fd < 0 {
        return None;
    }
    // SAFETY: raw_fd >= 0 is a freshly created, unshared file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let timeout = libc::timeval { tv_sec: 0, tv_usec: 250_000 };
    // SAFETY: valid owned fd and properly aligned timeval struct with exact byte size.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return None;
    }

    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    for (idx, family) in [libc::AF_INET as u8, libc::AF_INET6 as u8].into_iter().enumerate() {
        let mut req = [0u8; NLMSG_HDR_LEN + INET_DIAG_REQ_V2_LEN];
        let req_len = req.len() as u32;
        req[0..4].copy_from_slice(&req_len.to_ne_bytes());
        req[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
        req[8..12].copy_from_slice(&((idx as u32) + 1).to_ne_bytes());
        req[NLMSG_HDR_LEN] = family;
        req[NLMSG_HDR_LEN + 1] = libc::IPPROTO_TCP as u8;
        req[NLMSG_HDR_LEN + 4..NLMSG_HDR_LEN + 8].copy_from_slice(&(1u32 << TCP_ESTABLISHED).to_ne_bytes());

        // SAFETY: fd is live and req is a valid 72-byte stack buffer.
        let sent = unsafe { libc::send(fd.as_raw_fd(), req.as_ptr().cast(), req.len(), 0) };
        if sent != req.len() as isize {
            return None;
        }

        let mut done = false;
        for _ in 0..MAX_RECVS_PER_FAMILY {
            // SAFETY: fd is live and buf has 64 KiB of writable storage.
            let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n <= 0 {
                return None;
            }
            let n = n as usize;
            let mut off = 0usize;
            while off + NLMSG_HDR_LEN <= n {
                let mlen = u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
                let mtype = u16::from_ne_bytes([buf[off + 4], buf[off + 5]]);
                if mlen < NLMSG_HDR_LEN || off.saturating_add(mlen) > n {
                    return None;
                }
                if mtype == NLMSG_DONE {
                    done = true;
                    break;
                }
                if mtype == NLMSG_ERROR {
                    return None;
                }
                if mtype == SOCK_DIAG_BY_FAMILY && mlen >= NLMSG_HDR_LEN + INET_DIAG_MSG_LEN {
                    let msg = &buf[off + NLMSG_HDR_LEN..off + NLMSG_HDR_LEN + INET_DIAG_MSG_LEN];
                    if msg[1] == TCP_ESTABLISHED {
                        let dport = u16::from_be_bytes([msg[6], msg[7]]);
                        let inode = u64::from(u32::from_ne_bytes([msg[68], msg[69], msg[70], msg[71]]));
                        out.push((dport, inode));
                    }
                }
                let step = (mlen + 3) & !3;
                if step == 0 {
                    return None;
                }
                off = off.saturating_add(step);
            }
            if done {
                break;
            }
        }
        if !done {
            return None;
        }
    }
    Some(out)
}

/// `NETLINK_SOCK_DIAG` is Linux-only; off Linux callers use their existing fallback.
#[cfg(not(target_os = "linux"))]
pub fn established_tcp_sockets() -> Option<Vec<(u16, u64)>> {
    None
}

/// Wait until none of `pids`, each sent SIGKILL, runs any more, for at most `within`; a zombie runs no more. -> those that
/// still do. A stop that exits on the signal alone leaves them dying behind it, where whoever stopped it finds them.
pub fn gone_within(pids: &[u32], within: std::time::Duration) -> Vec<u32> {
    let began = std::time::Instant::now();
    let mut left = pids.to_vec();
    loop {
        left.retain(|&pid| process_starttime(pid).is_some());
        if left.is_empty() || began.elapsed() >= within {
            return left;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// How long a stop waits for the children it ended to be gone.
pub const EXIT_TAIL: std::time::Duration = std::time::Duration::from_secs(2);

/// End every child this process started but `keep`, and wait for them to be gone, at most `EXIT_TAIL`: a service that has
/// exited leaves none behind, not even one still dying. One that a thread still running starts meanwhile is ended too.
/// `who` opens the line that names any left. -> the pids it ended.
pub fn end_left_children(who: &str, keep: &[u32]) -> Vec<u32> {
    let until = std::time::Instant::now() + EXIT_TAIL;
    let (mut ended, mut left) = (Vec::new(), Vec::new());
    loop {
        let news: Vec<u32> = end_children_except(keep).into_iter().filter(|pid| !ended.contains(pid)).collect();
        if news.is_empty() { break; }
        left = gone_within(&news, until.saturating_duration_since(std::time::Instant::now()));
        ended.extend(news);
        if std::time::Instant::now() >= until { break; }
    }
    if !left.is_empty() { eprintln!("{who}: stop: children {left:?} still run {} s after SIGKILL", EXIT_TAIL.as_secs_f64()); }
    ended.sort_unstable();
    ended.dedup();
    ended
}

/// Parse `(pgrp, starttime)` from `/proc/<pid>/stat`: `Ok(None)` when the process is gone (no stat file, ESRCH),
/// a zombie (`Z`), dead (`X`/`x`, `EXIT_DEAD` during concurrent `release_task`), or its line does not parse; `Err`
/// when the stat exists but will not read (EACCES, EIO, a dangling link), which is UNKNOWN and must never read as a
/// gone process.
#[cfg(target_os = "linux")]
fn process_stat_identity(pid: u32) -> io::Result<Option<(libc::pid_t, i64)>> {
    let raw = match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(parse_stat_identity(&raw))
}

#[cfg(target_os = "linux")]
fn parse_stat_identity(raw: &[u8]) -> Option<(libc::pid_t, i64)> {
    let end = raw.iter().rposition(|b| *b == b')')?;
    let mut fields = raw.get(end + 2..)?.split(|b| *b == b' ');
    if matches!(fields.next(), Some(b"Z" | b"X" | b"x")) {
        return None;
    }
    let _ppid = fields.next()?;
    let pgrp: libc::pid_t = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    let starttime: i64 = std::str::from_utf8(fields.nth(16)?).ok()?.parse().ok()?;
    Some((pgrp, starttime))
}

/// Pack XNU's `(pbi_start_tvsec, pbi_start_tvusec)` into one opaque microsecond identity token.
#[cfg(any(target_os = "macos", test))]
fn macos_start_usec(sec: u64, usec: u64) -> Option<i64> {
    let total = sec.checked_mul(1_000_000)?.checked_add(usec)?;
    i64::try_from(total).ok()
}

/// Read `(pgrp, starttime_usec)` from `PROC_PIDTBSDINFO`: `Ok(None)` when the process is gone (`ESRCH`) or
/// a zombie (`SZOMB`); `Err` when the kernel refuses the read (e.g. `EPERM`), which is UNKNOWN.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn process_stat_identity(pid: u32) -> io::Result<Option<(libc::pid_t, i64)>> {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return Ok(None);
    };
    if raw_pid <= 0 {
        return Ok(None);
    }
    // SAFETY: proc_bsdinfo is plain C data; clearing thread-local errno via __error() ensures a 0 return
    // with no error does not inherit a stale errno.
    let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
    let expected = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let (rc, errno) = unsafe {
        let err_ptr = libc::__error();
        *err_ptr = 0;
        let rc = libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            expected,
        );
        (rc, *err_ptr)
    };
    if rc <= 0 {
        if errno == 0 || errno == libc::ESRCH {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(errno));
    }
    if rc != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected PROC_PIDTBSDINFO record size",
        ));
    }
    if info.pbi_status == libc::SZOMB {
        return Ok(None);
    }
    let Ok(pgrp) = libc::pid_t::try_from(info.pbi_pgid) else {
        return Ok(None);
    };
    let Some(start) = macos_start_usec(info.pbi_start_tvsec, info.pbi_start_tvusec) else {
        return Ok(None);
    };
    Ok(Some((pgrp, start)))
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
#[cfg(target_os = "linux")]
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

/// Deliver `SIGTERM` to `pid`'s process group on macOS after verifying live identity (`!SZOMB`,
/// `starttime == recorded`, `pgrp == pid`) via `PROC_PIDTBSDINFO`. XNU lacks `pidfd`, so delivery
/// uses `killpg(pid, SIGTERM)` and re-verifies identity on `EINTR`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn terminate_group_if_same(pid: u32, starttime: i64) -> io::Result<GroupSignalOutcome> {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid out of range"));
    };
    if raw_pid <= 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid must be greater than 1"));
    }
    loop {
        let Some((pgrp, live_start)) = process_stat_identity(pid)? else {
            return Ok(GroupSignalOutcome::Skipped);
        };
        if live_start != starttime {
            return Ok(GroupSignalOutcome::Skipped);
        }
        if pgrp != raw_pid {
            return Ok(GroupSignalOutcome::NotGroupLeader);
        }
        // SAFETY: raw_pid > 1 was just verified to be live, non-zombie, matching starttime, and its own
        // process-group leader via PROC_PIDTBSDINFO.
        let rc = unsafe { libc::killpg(raw_pid, libc::SIGTERM) };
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
        return Err(err);
    }
}

/// Outcome of identity-verified signaling of a live process (or its owned process group when it leads one).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerifiedSignalOutcome {
    /// Identity matched (`starttime` and live `!zombie`) and the signal was delivered to `pid`'s own process group
    /// (`pgrp == pid`, `pgrp > 1`, `pgrp != own_pgid`).
    SignaledGroup,
    /// Identity matched (`starttime` and live `!zombie`) and the signal was delivered to `pid` only (it is not its
    /// own process-group leader, so sibling processes in a shared group were untouched).
    SignaledPid,
    /// The process is absent, zombie, reaped, or carries a different start time; no signal was sent.
    Skipped,
    /// `pid <= 1`, `pid == getpid()`, or `pid == getpgrp()`; refused, no signal was sent.
    RefusedSelf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(unsafe_code)]
fn is_self_or_own_pgid(raw_pid: libc::pid_t) -> (bool, libc::pid_t) {
    // SAFETY: getpid(2) and getpgrp(2) are read-only POSIX queries with no side effects.
    let own_pid = unsafe { libc::getpid() };
    let own_pgid = unsafe { libc::getpgrp() };
    let refused = raw_pid <= 1 || raw_pid == own_pid || (own_pgid > 0 && raw_pid == own_pgid);
    (refused, own_pgid)
}

/// Deliver `sig` (`SIGTERM`, `SIGKILL`, ...) to `pid` — or to its entire process group when `pid` is its own
/// process-group leader (`pgrp == pid && pgrp != own_pgid`) — ONLY while kernel identity proves `pid` is still the
/// live non-zombie process born at `starttime`.
///
/// Refuses `pid <= 1`, our own PID, and our own process-group leader (`VerifiedSignalOutcome::RefusedSelf`), and
/// leaves recycled PIDs untouched (`VerifiedSignalOutcome::Skipped`). When `pid` is not its own group leader, only
/// `pid` is signaled so sibling processes in a shared group are spared.
#[cfg(target_os = "linux")]
pub fn signal_verified(pid: u32, starttime: u64, sig: i32) -> io::Result<VerifiedSignalOutcome> {
    signal_verified_linux(pid, starttime, sig, true)
}

/// Like `signal_verified`, but use only the verified pidfd even for a group leader.
/// Never targets the group and never falls back to a numerical PID.
#[cfg(target_os = "linux")]
pub fn signal_pid_verified(pid: u32, starttime: u64, sig: i32) -> io::Result<VerifiedSignalOutcome> {
    signal_verified_linux(pid, starttime, sig, false)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn signal_verified_linux(pid: u32, starttime: u64, sig: i32, allow_group: bool) -> io::Result<VerifiedSignalOutcome> {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid out of range"));
    };
    let (refused, own_pgid) = is_self_or_own_pgid(raw_pid);
    if refused {
        return Ok(VerifiedSignalOutcome::RefusedSelf);
    }
    let Ok(expected_start) = i64::try_from(starttime) else {
        return Ok(VerifiedSignalOutcome::Skipped);
    };
    // SAFETY: pidfd_open(2) takes a positive pid and flags (0) and returns a new descriptor or -1.
    let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw_pid, 0u32) };
    if raw_fd == -1 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(VerifiedSignalOutcome::Skipped);
        }
        return Err(err);
    }
    // SAFETY: the kernel just returned this owned pidfd descriptor to us.
    let pidfd = unsafe { OwnedFd::from_raw_fd(raw_fd as RawFd) };

    let Some((pgrp, live_start)) = process_stat_identity(pid)? else {
        return Ok(VerifiedSignalOutcome::Skipped);
    };
    if live_start != expected_start {
        return Ok(VerifiedSignalOutcome::Skipped);
    }
    // Confirm the held pidfd still refers to the same live process after reading /proc/<pid>/stat.
    loop {
        // SAFETY: pidfd is held open; signal 0 probes liveness without delivering a signal.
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
            return Ok(VerifiedSignalOutcome::Skipped);
        }
        return Err(err);
    }

    let target_group = allow_group && pgrp == raw_pid && pgrp > 1 && pgrp != own_pgid;
    if target_group {
        loop {
            // SAFETY: pidfd is held open and verified to match (pid, starttime, pgrp == pid != own_pgid).
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    sig as libc::c_int,
                    ptr::null::<libc::siginfo_t>(),
                    libc::PIDFD_SIGNAL_PROCESS_GROUP,
                )
            };
            if rc == 0 {
                return Ok(VerifiedSignalOutcome::SignaledGroup);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(VerifiedSignalOutcome::Skipped);
            }
            if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) {
                // Linux < 6.9 lacks PIDFD_SIGNAL_PROCESS_GROUP; fall back to kill(-pgrp, sig) while pidfd is held.
                // SAFETY: pidfd is still open and pgrp > 1 && pgrp != own_pgid was verified above.
                let pg_now = unsafe { libc::getpgid(raw_pid) };
                if pg_now != pgrp {
                    return Ok(VerifiedSignalOutcome::Skipped);
                }
                let krc = unsafe { libc::kill(-pgrp, sig) };
                if krc == 0 {
                    return Ok(VerifiedSignalOutcome::SignaledGroup);
                }
                let kerr = io::Error::last_os_error();
                if kerr.raw_os_error() == Some(libc::ESRCH) {
                    return Ok(VerifiedSignalOutcome::Skipped);
                }
                return Err(kerr);
            }
            return Err(err);
        }
    }

    loop {
        // SAFETY: pidfd is held open and verified to match (pid, starttime); flags=0 signals only this pid.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                sig as libc::c_int,
                ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc == 0 {
            return Ok(VerifiedSignalOutcome::SignaledPid);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(VerifiedSignalOutcome::Skipped);
        }
        return Err(err);
    }
}

/// Deliver `sig` (`SIGTERM`, `SIGKILL`, ...) to `pid` — or to `-pgid` when `pid` leads its own process group
/// (`pgrp == pid && pgrp != own_pgid`) — on macOS after verifying live identity (`!SZOMB`, `starttime == recorded`)
/// via `PROC_PIDTBSDINFO`. Re-verifies identity on `EINTR`; no `/proc` dependency.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn signal_verified(pid: u32, starttime: u64, sig: i32) -> io::Result<VerifiedSignalOutcome> {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "pid out of range"));
    };
    let (refused, own_pgid) = is_self_or_own_pgid(raw_pid);
    if refused {
        return Ok(VerifiedSignalOutcome::RefusedSelf);
    }
    let Ok(expected_start) = i64::try_from(starttime) else {
        return Ok(VerifiedSignalOutcome::Skipped);
    };
    loop {
        let Some((pgrp, live_start)) = process_stat_identity(pid)? else {
            return Ok(VerifiedSignalOutcome::Skipped);
        };
        if live_start != expected_start {
            return Ok(VerifiedSignalOutcome::Skipped);
        }
        let target_group = pgrp == raw_pid && pgrp > 1 && pgrp != own_pgid;
        // SAFETY: raw_pid > 1 and (if target_group) pgrp > 1 && pgrp != own_pgid were just verified live with
        // matching starttime via PROC_PIDTBSDINFO.
        let rc = if target_group {
            unsafe { libc::kill(-pgrp, sig) }
        } else {
            unsafe { libc::kill(raw_pid, sig) }
        };
        if rc == 0 {
            return Ok(if target_group {
                VerifiedSignalOutcome::SignaledGroup
            } else {
                VerifiedSignalOutcome::SignaledPid
            });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(VerifiedSignalOutcome::Skipped);
        }
        return Err(err);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn signal_verified(_pid: u32, _starttime: u64, _sig: i32) -> io::Result<VerifiedSignalOutcome> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "signal_verified is unsupported on this platform"))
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

/// SIGKILL every process this one started and has not reaped (`children`) but `keep`; the pids it signalled.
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
    #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
        let kids = direct_children(proc_root, pid);
        #[cfg(target_os = "macos")]
        let kids = direct_children_macos(pid);
        for kid in kids {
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

#[cfg(target_os = "linux")]
fn schedstat(path: &Path) -> Option<Duration> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(Duration::from_nanos(
        text.split_whitespace().next()?.parse().ok()?,
    ))
}

/// `cmd`'s child starts with the control signals this process blocks for itself open again, for a program that hands its
/// mask on: a tmux server does, to every window.
#[allow(unsafe_code)]
pub fn open_control_signals(cmd: &mut Command) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: all that `restore_control_signals` calls is async-signal-safe.
        unsafe { cmd.pre_exec(crate::managed_process::restore_control_signals) };
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = cmd;
}

/// Spawn `cmd` in a new session (`setsid(2)`), matching Python's `start_new_session=True`. The control signals the
/// server blocks for itself are open again in the child, so a stop of the session ends all of its group.
#[allow(unsafe_code)]
pub fn spawn_new_session(cmd: &mut Command) -> io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `libc::setsid()` is async-signal-safe and takes no pointers or shared state; so is all that
        // `restore_control_signals` calls.
        unsafe {
            cmd.pre_exec(|| {
                crate::nofile::restore_current_process_after_fork();
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                crate::managed_process::restore_control_signals()?;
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
        // SAFETY: prctl(PR_SET_PDEATHSIG) takes the signal by value.
        if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: getppid(2) is a read-only query.
    let now = unsafe { libc::getppid() };
    if u32::try_from(now).ok() != Some(parent) {
        return Err(io::Error::other(format!("the parent {parent} is gone (this process's parent is now {now})")));
    }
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
/// [`signal_group`].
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

/// Parsed macOS `sysctl([CTL_KERN, KERN_PROCARGS2, pid])` buffer: executable path, `argv`, and `envp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcArgs2 {
    pub exec_path: Vec<u8>,
    pub argv: Vec<Vec<u8>>,
    pub envp: Vec<Vec<u8>>,
}

impl ProcArgs2 {
    /// Format `argv` as NUL-terminated bytes matching Linux `/proc/<pid>/cmdline`.
    pub fn cmdline_bytes(&self) -> Vec<u8> {
        join_nul_terminated(&self.argv)
    }

    /// Format `envp` as NUL-terminated bytes matching Linux `/proc/<pid>/environ`.
    pub fn environ_bytes(&self) -> Vec<u8> {
        join_nul_terminated(&self.envp)
    }
}

fn join_nul_terminated(items: &[Vec<u8>]) -> Vec<u8> {
    if items.is_empty() {
        return Vec::new();
    }
    let cap: usize = items.iter().map(|item| item.len().saturating_add(1)).sum();
    let mut out = Vec::with_capacity(cap);
    for item in items {
        out.extend_from_slice(item);
        out.push(0);
    }
    out
}

/// Parse a raw `KERN_PROCARGS2` byte buffer into `(exec_path, argv, envp)`.
///
/// Layout written by XNU `sysctl_procargsx`:
/// `[4-byte native-endian i32 argc] [exec_path\0] [0+ NUL padding] [argv[0]\0 .. argv[argc-1]\0] [0+ NUL padding] [envp[0]\0 .. envp[k]\0]`.
/// Bounds-checked and fail-closed on truncated or malformed headers/arguments; never panics or over-allocates.
pub fn parse_kern_procargs2(raw: &[u8]) -> Option<ProcArgs2> {
    let argc_bytes: [u8; 4] = raw.get(0..4)?.try_into().ok()?;
    let argc = i32::from_ne_bytes(argc_bytes);
    if argc < 0 {
        return None;
    }
    let argc = usize::try_from(argc).ok()?;
    let mut pos = 4usize;

    let exec_rel = raw.get(pos..)?.iter().position(|&b| b == 0)?;
    let exec_path = raw[pos..pos + exec_rel].to_vec();
    pos += exec_rel + 1;

    while pos < raw.len() && raw[pos] == 0 {
        pos += 1;
    }

    let mut argv = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        if pos >= raw.len() {
            return None;
        }
        let rel = raw[pos..].iter().position(|&b| b == 0)?;
        argv.push(raw[pos..pos + rel].to_vec());
        pos += rel + 1;
    }

    while pos < raw.len() && raw[pos] == 0 {
        pos += 1;
    }

    let mut envp = Vec::new();
    while pos < raw.len() && raw[pos] != 0 {
        let Some(rel) = raw[pos..].iter().position(|&b| b == 0) else {
            break;
        };
        envp.push(raw[pos..pos + rel].to_vec());
        pos += rel + 1;
    }

    Some(ProcArgs2 { exec_path, argv, envp })
}

/// Render a minimal non-namespaced `/proc/<pid>/status` payload (no `NSpid:` line).
pub fn format_synthetic_status(comm: &str, ppid: u32, uid: u32) -> String {
    let clean: String = comm.chars().filter(|&c| c != '\n' && c != '\r').collect();
    format!("Name:\t{clean}\nPPid:\t{ppid}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n")
}

/// Render a Linux-shaped `/proc/<pid>/stat` line carrying `(pid, comm, ppid, pgid, sid, starttime)`.
pub fn format_synthetic_stat(pid: u32, comm: &str, ppid: u32, pgid: u32, sid: i32, starttime: u64) -> String {
    let clean: String = comm.chars().filter(|&c| c != '\n' && c != '\r').collect();
    // Fields after `)`: 0=state, 1=ppid, 2=pgrp, 3=session, 4..18=15 zeroes, 19=starttime.
    format!("{pid} ({clean}) R {ppid} {pgid} {sid} 0 -1 0 0 0 0 0 0 0 0 0 0 0 1 0 {starttime}\n")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_life_sid(_pid: u32) -> Option<(u64, i64)> {
    None
}

/// Process `(comm, ppid)` from the live OS (`/proc/<pid>/stat` on Linux; `PROC_PIDTBSDINFO` on macOS).
/// Returns `None` when the process is gone, unreadable, or malformed.
#[cfg(target_os = "linux")]
pub fn process_comm_and_ppid(pid: u32) -> Option<(String, u32)> {
    let raw = crate::fs::read_regular(&Path::new("/proc").join(pid.to_string()).join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&raw);
    let close = stat.rfind(')')?;
    let comm = stat[..close].split_once('(').map_or("", |(_, c)| c).to_owned();
    let ppid = stat[close + 1..].split_whitespace().nth(1)?.parse::<u32>().ok()?;
    Some((comm, ppid))
}

/// Process `(comm, ppid)` from XNU `PROC_PIDTBSDINFO` (`None` when gone, zombie, or unreadable).
#[cfg(target_os = "macos")]
pub fn process_comm_and_ppid(pid: u32) -> Option<(String, u32)> {
    let info = macos_bsdinfo(pid).ok().flatten()?;
    Some((info.comm, info.ppid))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_comm_and_ppid(_pid: u32) -> Option<(String, u32)> {
    None
}

/// This process's `(pgid, sid)` from `getpgrp(2)` and `getsid(0)` (`None` for any non-positive result).
#[allow(unsafe_code)]
pub fn own_pgid_and_sid() -> (Option<u32>, Option<u32>) {
    // SAFETY: getpgrp(2) and getsid(0) are read-only POSIX queries with no pointer arguments.
    let pgid = unsafe { libc::getpgrp() };
    let sid = unsafe { libc::getsid(0) };
    (
        u32::try_from(pgid).ok().filter(|&v| v > 0),
        u32::try_from(sid).ok().filter(|&v| v > 0),
    )
}

/// How long this process has run, in seconds: boot uptime (`/proc/uptime`) less `/proc/self/stat`'s
/// start ticks past boot (`USER_HZ = 100.0`).
#[cfg(target_os = "linux")]
pub fn process_age_secs() -> Option<f64> {
    const PROC_READ_BYTES: u64 = 4096;
    const USER_HZ: f64 = 100.0;
    let proc_text = |path: &str| {
        crate::fs::read_no_follow(Path::new(path), PROC_READ_BYTES, false)
            .ok()
            .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned())
    };
    let stat = proc_text("/proc/self/stat")?;
    let ticks: f64 = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()?;
    let up: f64 = proc_text("/proc/uptime")?.split_whitespace().next()?.parse().ok()?;
    Some((up - ticks / USER_HZ).max(0.0))
}

/// When this process started as a Unix epoch second (`UtcTimestamp::now() - process_age_secs()`).
#[cfg(target_os = "linux")]
pub fn process_started_epoch() -> Option<f64> {
    Some(crate::time::UtcTimestamp::now()?.as_unix_f64() - process_age_secs()?)
}

/// When this process started as a Unix epoch second from XNU `PROC_PIDTBSDINFO` (`pbi_start_tvsec` + `pbi_start_tvusec`).
#[cfg(target_os = "macos")]
pub fn process_started_epoch() -> Option<f64> {
    macos_bsdinfo(std::process::id()).ok().flatten().map(|info| info.start_epoch_secs())
}

/// How long this process has run, in seconds: wall clock now less XNU `PROC_PIDTBSDINFO` start epoch.
#[cfg(target_os = "macos")]
pub fn process_age_secs() -> Option<f64> {
    let started = process_started_epoch()?;
    let now = crate::time::UtcTimestamp::now()?.as_unix_f64();
    Some((now - started).max(0.0))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_started_epoch() -> Option<f64> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_age_secs() -> Option<f64> {
    None
}

/// Process `(state_letter, starttime)` from the live OS (`/proc/<pid>/stat` fields 3 & 22 on Linux;
/// `PROC_PIDTBSDINFO` on macOS, returning `Err(NotFound)` when gone or zombie).
#[cfg(target_os = "linux")]
pub fn process_state_and_starttime(pid: u32) -> Result<(String, u64), io::ErrorKind> {
    let raw = crate::fs::read_regular(&Path::new("/proc").join(pid.to_string()).join("stat"))
        .map_err(|e| e.kind())?;
    let tail = std::str::from_utf8(&raw)
        .ok()
        .and_then(|s| s.rsplit_once(')'))
        .ok_or(io::ErrorKind::InvalidData)?
        .1;
    let mut parts = tail.split_whitespace();
    let state = parts.next().ok_or(io::ErrorKind::InvalidData)?.to_owned();
    let start = parts
        .nth(18)
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok((state, start))
}

/// Process `(state_letter, starttime_usec)` from XNU `PROC_PIDTBSDINFO`: returns `Err(NotFound)` when gone or zombie.
#[cfg(target_os = "macos")]
pub fn process_state_and_starttime(pid: u32) -> Result<(String, u64), io::ErrorKind> {
    match macos_bsdinfo(pid) {
        Ok(Some(info)) => Ok(("R".to_owned(), info.starttime)),
        Ok(None) => Err(io::ErrorKind::NotFound),
        Err(err) => Err(err.kind()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_state_and_starttime(_pid: u32) -> Result<(String, u64), io::ErrorKind> {
    Err(io::ErrorKind::Unsupported)
}

/// The program this process runs.
pub fn running_exe() -> Option<std::path::PathBuf> {
    std::fs::read_link("/proc/self/exe").or_else(|_| std::env::current_exe().and_then(std::fs::canonicalize)).ok()
}

/// The release a binary at `exe` runs from: the directory two up from it (`<release>/bin/fleetd`) when that directory sits
/// directly in a `releases` directory, else None (a build tree, a test).
pub fn release_of(exe: &Path) -> Option<String> {
    let tree = exe.parent()?.parent()?;
    if tree.parent()?.file_name()? != "releases" {
        return None;
    }
    tree.file_name()?.to_str().map(str::to_owned)
}

/// The release this process runs from, by [`release_of`].
pub fn own_release() -> Option<String> {
    release_of(&running_exe()?)
}

/// This host boot's unique identifier (`/proc/sys/kernel/random/boot_id` on Linux; `kern.bootsessionuuid` on macOS).
#[cfg(target_os = "linux")]
pub fn host_boot_id() -> Option<String> {
    crate::fs::read_regular(Path::new("/proc/sys/kernel/random/boot_id"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// This host boot's unique identifier from `sysctlbyname("kern.bootsessionuuid")`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn host_boot_id() -> Option<String> {
    let name = b"kern.bootsessionuuid\0";
    let mut buf = [0u8; 128];
    let mut len: libc::size_t = buf.len();
    // SAFETY: name is NUL-terminated ASCII; buf holds len writable bytes for sysctlbyname.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr().cast(),
            buf.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let used = len.min(buf.len());
    let slice = &buf[..used];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(used);
    let text = std::str::from_utf8(&slice[..end]).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn host_boot_id() -> Option<String> {
    None
}

/// This host boot's epoch second (`/proc/stat` `btime` on Linux; `CTL_KERN`/`KERN_BOOTTIME` on macOS).
#[cfg(target_os = "linux")]
pub fn host_boot_epoch() -> Option<f64> {
    let stat = crate::fs::read_regular(Path::new("/proc/stat"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())?;
    stat.lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

/// This host boot's epoch second from `sysctl([CTL_KERN, KERN_BOOTTIME])`.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn host_boot_epoch() -> Option<f64> {
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    // SAFETY: timeval is plain C data and zero-initializable; sysctl writes exactly sizeof(timeval).
    let mut tv: libc::timeval = unsafe { zeroed() };
    let mut len: libc::size_t = size_of::<libc::timeval>();
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut tv as *mut libc::timeval).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len != size_of::<libc::timeval>() || tv.tv_sec <= 0 {
        return None;
    }
    Some(tv.tv_sec as f64 + (tv.tv_usec as f64) / 1_000_000.0)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn host_boot_epoch() -> Option<f64> {
    None
}

/// XNU `<libproc.h>` / `<sys/proc_info.h>` process-table and descriptor inspection primitives for macOS.
#[cfg(target_os = "macos")]
mod macos_proc {
    use super::*;

    /// `<libproc.h>`: `PROC_ALL_PIDS` (list every live process visible to the caller).
    const PROC_ALL_PIDS: u32 = 1;
    /// `<libproc.h>`: `PROC_UID_ONLY` (effective-UID filter for `proc_listpids`).
    const PROC_UID_ONLY: u32 = 4;
    /// `<sys/proc_info.h>`: `PROC_PIDFDVNODEPATHINFO` flavor for `proc_pidfdinfo`.
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

    /// `<sys/proc_info.h>`: `struct proc_fileinfo` (24 bytes on 64-bit Darwin).
    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(dead_code)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: libc::off_t,
        fi_type: i32,
        fi_guardflags: u32,
    }

    /// `<sys/proc_info.h>`: `struct vnode_fdinfowithpath` (`PROC_PIDFDVNODEPATHINFO_SIZE == 1200`).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VnodeFdInfoWithPath {
        _pfi: ProcFileInfo,
        pvip: libc::vnode_info_path,
    }

    const _: () = assert!(size_of::<VnodeFdInfoWithPath>() == 1200);

    /// Snapshot of one live non-zombie Darwin process from `PROC_PIDTBSDINFO` + `getsid(2)`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MacOsProcInfo {
        pub pid: u32,
        pub ppid: u32,
        pub pgid: u32,
        pub tpgid: i32,
        pub sid: i32,
        pub uid: u32,
        pub ruid: u32,
        pub comm: String,
        /// Microseconds since Unix epoch (`pbi_start_tvsec * 1_000_000 + pbi_start_tvusec`).
        pub starttime: u64,
    }

    impl MacOsProcInfo {
        /// Process start time as Unix epoch seconds.
        pub fn start_epoch_secs(&self) -> f64 {
            self.starttime as f64 / 1_000_000.0
        }
    }

    /// File-descriptor kind mapped from XNU `PROX_FDTYPE_*` and vnode `vst_mode`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MacOsFdKind {
        Fifo,
        Socket,
        Regular,
        Char,
        Other,
    }

    struct MacOsFdVnode {
        mode: u16,
        openflags: u32,
        path: String,
    }

    fn c_char_slice_to_string(buf: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn c_char_grid_to_string(grid: &[[libc::c_char; 32]; 32]) -> String {
        let bytes: Vec<u8> = grid
            .iter()
            .flatten()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// List live PIDs matching `(kind, typeinfo)` via `proc_listpids`.
    #[allow(unsafe_code)]
    fn macos_list_pids(kind: u32, typeinfo: u32) -> io::Result<Vec<u32>> {
        // SAFETY: proc_listpids(kind, typeinfo, NULL, 0) queries needed byte size without writing memory.
        let (init_bytes, init_errno) = unsafe {
            let err_ptr = libc::__error();
            *err_ptr = 0;
            let rc = libc::proc_listpids(kind, typeinfo, ptr::null_mut(), 0);
            (rc, *err_ptr)
        };
        if init_bytes < 0 {
            return Err(io::Error::from_raw_os_error(init_errno));
        }
        if init_bytes == 0 {
            return if init_errno == 0 {
                Ok(Vec::new())
            } else {
                Err(io::Error::from_raw_os_error(init_errno))
            };
        }
        let pid_size = size_of::<libc::pid_t>();
        let mut cap_pids = ((init_bytes as usize) / pid_size).saturating_add(64);
        for attempt in 0..4 {
            let byte_len = cap_pids
                .checked_mul(pid_size)
                .and_then(|n| libc::c_int::try_from(n).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "pid list buffer overflow"))?;
            let mut buf: Vec<libc::pid_t> = vec![0; cap_pids];
            // SAFETY: buf holds cap_pids writable pid_t elements, exactly byte_len bytes; proc_listpids
            // returns the number of bytes populated (or <= 0 on error/empty).
            let (rc, errno) = unsafe {
                let err_ptr = libc::__error();
                *err_ptr = 0;
                let rc = libc::proc_listpids(kind, typeinfo, buf.as_mut_ptr().cast(), byte_len);
                (rc, *err_ptr)
            };
            if rc < 0 {
                return Err(io::Error::from_raw_os_error(errno));
            }
            if rc == 0 {
                return if errno == 0 {
                    Ok(Vec::new())
                } else {
                    Err(io::Error::from_raw_os_error(errno))
                };
            }
            let count = ((rc as usize) / pid_size).min(buf.len());
            if count == buf.len() && attempt < 3 {
                cap_pids = cap_pids.saturating_mul(2);
                continue;
            }
            let mut pids: Vec<u32> = buf[..count]
                .iter()
                .filter_map(|&p| u32::try_from(p).ok().filter(|&p| p > 0))
                .collect();
            pids.sort_unstable();
            pids.dedup();
            return Ok(pids);
        }
        Err(io::Error::other("proc_listpids did not converge after buffer growth"))
    }

    /// List live PIDs whose effective UID matches `uid` via `proc_listpids(PROC_UID_ONLY, uid, ...)`.
    pub fn macos_list_pids_for_uid(uid: u32) -> io::Result<Vec<u32>> {
        macos_list_pids(PROC_UID_ONLY, uid)
    }

    /// List all live PIDs visible on the host via `proc_listpids(PROC_ALL_PIDS, 0, ...)`.
    pub fn macos_list_all_pids() -> io::Result<Vec<u32>> {
        macos_list_pids(PROC_ALL_PIDS, 0)
    }

    /// Read `PROC_PIDTBSDINFO` + `getsid(2)` for `pid`: `Ok(None)` when absent (`ESRCH`) or zombie (`SZOMB`).
    #[allow(unsafe_code)]
    pub fn macos_bsdinfo(pid: u32) -> io::Result<Option<MacOsProcInfo>> {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return Ok(None);
        };
        if raw_pid <= 0 {
            return Ok(None);
        }
        // SAFETY: proc_bsdinfo is plain C data; clearing thread-local errno via __error() avoids stale errno.
        let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
        let expected = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let (rc, errno) = unsafe {
            let err_ptr = libc::__error();
            *err_ptr = 0;
            let rc = libc::proc_pidinfo(
                raw_pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                expected,
            );
            (rc, *err_ptr)
        };
        if rc <= 0 {
            if errno == 0 || errno == libc::ESRCH {
                return Ok(None);
            }
            return Err(io::Error::from_raw_os_error(errno));
        }
        if rc != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected PROC_PIDTBSDINFO record size",
            ));
        }
        if info.pbi_status == libc::SZOMB {
            return Ok(None);
        }
        let Some(start_i64) = macos_start_usec(info.pbi_start_tvsec, info.pbi_start_tvusec) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "process start time overflowed u64/i64 microseconds",
            ));
        };
        let Ok(starttime) = u64::try_from(start_i64) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "negative process start time",
            ));
        };
        let name = c_char_slice_to_string(&info.pbi_name);
        let comm = if name.is_empty() {
            c_char_slice_to_string(&info.pbi_comm)
        } else {
            name
        };
        // SAFETY: getsid(2) is a read-only query on a positive pid.
        let sid_raw = unsafe { libc::getsid(raw_pid) };
        let sid = if sid_raw > 0 { sid_raw } else { 0 };
        Ok(Some(MacOsProcInfo {
            pid: info.pbi_pid,
            ppid: info.pbi_ppid,
            pgid: info.pbi_pgid,
            tpgid: info.e_tpgid as i32,
            sid,
            uid: info.pbi_uid,
            ruid: info.pbi_ruid,
            comm,
            starttime,
        }))
    }

    /// Does `pid` currently exist (`kill(pid, 0)` succeeds or fails with `EPERM`)?
    #[allow(unsafe_code)]
    pub fn macos_pid_exists(pid: u32) -> bool {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if raw_pid <= 0 {
            return false;
        }
        // SAFETY: kill(pid, 0) probes process existence without delivering a signal.
        if unsafe { libc::kill(raw_pid, 0) } == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// Executable path of `pid` via `proc_pidpath`.
    #[allow(unsafe_code)]
    pub fn macos_pidpath(pid: u32) -> io::Result<String> {
        let raw_pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: buf holds PROC_PIDPATHINFO_MAXSIZE writable bytes for proc_pidpath.
        let (rc, errno) = unsafe {
            let err_ptr = libc::__error();
            *err_ptr = 0;
            let rc = libc::proc_pidpath(raw_pid, buf.as_mut_ptr().cast(), buf.len() as u32);
            (rc, *err_ptr)
        };
        if rc <= 0 {
            if errno == 0 || errno == libc::ESRCH || errno == libc::ENOENT {
                return Err(io::Error::new(io::ErrorKind::NotFound, "process executable path not found"));
            }
            return Err(io::Error::from_raw_os_error(errno));
        }
        let len = (rc as usize).min(buf.len());
        let slice = &buf[..len];
        let end = slice.iter().position(|&b| b == 0).unwrap_or(len);
        Ok(String::from_utf8_lossy(&slice[..end]).into_owned())
    }

    /// Current working directory of `pid` via `PROC_PIDVNODEPATHINFO`.
    #[allow(unsafe_code)]
    pub fn macos_cwd(pid: u32) -> io::Result<String> {
        let raw_pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
        // SAFETY: proc_vnodepathinfo is plain C data and zero-initializable.
        let mut info: libc::proc_vnodepathinfo = unsafe { zeroed() };
        let expected = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let (rc, errno) = unsafe {
            let err_ptr = libc::__error();
            *err_ptr = 0;
            let rc = libc::proc_pidinfo(
                raw_pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                expected,
            );
            (rc, *err_ptr)
        };
        if rc <= 0 {
            if errno == 0 || errno == libc::ESRCH || errno == libc::ENOENT {
                return Err(io::Error::new(io::ErrorKind::NotFound, "process cwd not found"));
            }
            return Err(io::Error::from_raw_os_error(errno));
        }
        if rc != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected PROC_PIDVNODEPATHINFO record size",
            ));
        }
        let path = c_char_grid_to_string(&info.pvi_cdir.vip_path);
        if path.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "empty process cwd"));
        }
        Ok(path)
    }

    #[allow(unsafe_code)]
    fn macos_argmax() -> usize {
        static ARGMAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *ARGMAX.get_or_init(|| {
            let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
            let mut argmax: libc::c_int = 0;
            let mut len: libc::size_t = size_of::<libc::c_int>();
            // SAFETY: sysctl writes one c_int into argmax.
            let rc = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    2,
                    (&mut argmax as *mut libc::c_int).cast(),
                    &mut len,
                    ptr::null_mut(),
                    0,
                )
            };
            if rc == 0 && argmax > 0 {
                (argmax as usize).clamp(65_536, 4 * 1024 * 1024)
            } else {
                262_144
            }
        })
    }

    /// Read and parse `sysctl([CTL_KERN, KERN_PROCARGS2, pid])`.
    ///
    /// Maps gone PIDs to `NotFound` and live SIP/hardened daemons whose `KERN_PROCARGS2` returns `EINVAL`/`EPERM`
    /// to `PermissionDenied` so callers' non-dumpable-daemon guards handle them identically to Linux `EACCES`.
    #[allow(unsafe_code)]
    pub fn macos_procargs2(pid: u32) -> io::Result<ProcArgs2> {
        let raw_pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
        let mut cap = macos_argmax();
        for attempt in 0..4 {
            let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, raw_pid];
            let mut buf = vec![0u8; cap];
            let mut len: libc::size_t = buf.len();
            // SAFETY: mib has 3 elements; buf holds len writable bytes for sysctl.
            let rc = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    ptr::null_mut(),
                    0,
                )
            };
            if rc == 0 {
                let used = len.min(buf.len());
                buf.truncate(used);
                return parse_kern_procargs2(&buf).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "KERN_PROCARGS2 buffer would not parse")
                });
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOMEM) if attempt < 3 && cap < 8 * 1024 * 1024 => {
                    cap = cap.saturating_mul(2).min(8 * 1024 * 1024);
                    continue;
                }
                Some(libc::ESRCH | libc::ENOENT) => {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "process not found"));
                }
                Some(libc::EINVAL) => {
                    if !macos_pid_exists(pid) {
                        return Err(io::Error::new(io::ErrorKind::NotFound, "process not found"));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "KERN_PROCARGS2 refused for live process",
                    ));
                }
                _ => return Err(err),
            }
        }
        Err(io::Error::other("KERN_PROCARGS2 exceeded buffer growth limit"))
    }

    #[allow(unsafe_code)]
    fn macos_list_fds(pid: u32) -> io::Result<Vec<(i32, u32)>> {
        let raw_pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
        let entry_size = size_of::<libc::proc_fdinfo>();
        // SAFETY: proc_pidinfo(PROC_PIDLISTFDS, NULL, 0) queries needed byte size without writing memory.
        let (init_bytes, init_errno) = unsafe {
            let err_ptr = libc::__error();
            *err_ptr = 0;
            let rc = libc::proc_pidinfo(raw_pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0);
            (rc, *err_ptr)
        };
        if init_bytes < 0 {
            if init_errno == libc::ESRCH || init_errno == libc::ENOENT {
                return Err(io::Error::new(io::ErrorKind::NotFound, "process not found"));
            }
            return Err(io::Error::from_raw_os_error(init_errno));
        }
        if init_bytes == 0 {
            return if init_errno == 0 {
                Ok(Vec::new())
            } else if init_errno == libc::ESRCH || init_errno == libc::ENOENT {
                Err(io::Error::new(io::ErrorKind::NotFound, "process not found"))
            } else {
                Err(io::Error::from_raw_os_error(init_errno))
            };
        }
        let mut cap = ((init_bytes as usize) / entry_size).saturating_add(16);
        for attempt in 0..4 {
            let byte_len = cap
                .checked_mul(entry_size)
                .and_then(|n| libc::c_int::try_from(n).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "fd list buffer overflow"))?;
            // SAFETY: proc_fdinfo is plain C data and zero-initializable.
            let mut buf: Vec<libc::proc_fdinfo> = vec![unsafe { zeroed() }; cap];
            let (rc, errno) = unsafe {
                let err_ptr = libc::__error();
                *err_ptr = 0;
                let rc = libc::proc_pidinfo(
                    raw_pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                );
                (rc, *err_ptr)
            };
            if rc <= 0 {
                if errno == 0 {
                    return Ok(Vec::new());
                }
                if errno == libc::ESRCH || errno == libc::ENOENT {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "process not found"));
                }
                return Err(io::Error::from_raw_os_error(errno));
            }
            let count = ((rc as usize) / entry_size).min(buf.len());
            if count == buf.len() && attempt < 3 {
                cap = cap.saturating_mul(2);
                continue;
            }
            return Ok(buf[..count].iter().map(|f| (f.proc_fd, f.proc_fdtype)).collect());
        }
        Err(io::Error::other("PROC_PIDLISTFDS did not converge after buffer growth"))
    }

    #[allow(unsafe_code)]
    fn macos_fd_vnode(pid: u32, fd: i32) -> io::Result<MacOsFdVnode> {
        let raw_pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "invalid pid"))?;
        // SAFETY: VnodeFdInfoWithPath is #[repr(C)] plain C data matching XNU struct vnode_fdinfowithpath.
        let mut info: VnodeFdInfoWithPath = unsafe { zeroed() };
        let expected = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        let (rc, errno) = unsafe {
            let err_ptr = libc::__error();
            *err_ptr = 0;
            let rc = libc::proc_pidfdinfo(
                raw_pid,
                fd,
                PROC_PIDFDVNODEPATHINFO,
                (&mut info as *mut VnodeFdInfoWithPath).cast(),
                expected,
            );
            (rc, *err_ptr)
        };
        if rc <= 0 {
            if errno == 0 || errno == libc::EBADF || errno == libc::ENOENT || errno == libc::ESRCH {
                return Err(io::Error::new(io::ErrorKind::NotFound, "fd vnode not found"));
            }
            return Err(io::Error::from_raw_os_error(errno));
        }
        if rc != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected PROC_PIDFDVNODEPATHINFO record size",
            ));
        }
        Ok(MacOsFdVnode {
            mode: info.pvip.vip_vi.vi_stat.vst_mode,
            openflags: info._pfi.fi_openflags,
            path: c_char_grid_to_string(&info.pvip.vip_path),
        })
    }

    /// Classify open descriptor `fd` of `pid` on macOS via `PROC_PIDLISTFDS` + `PROC_PIDFDVNODEPATHINFO`.
    pub fn macos_fd_kind(pid: u32, fd: u32) -> io::Result<MacOsFdKind> {
        let fd_i32 = i32::try_from(fd)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "fd out of range"))?;
        let fds = macos_list_fds(pid)?;
        let Some((_, fdtype)) = fds.into_iter().find(|&(num, _)| num == fd_i32) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "fd not open"));
        };
        match libc::c_int::try_from(fdtype).ok() {
            Some(libc::PROX_FDTYPE_PIPE) => Ok(MacOsFdKind::Fifo),
            Some(libc::PROX_FDTYPE_SOCKET) => Ok(MacOsFdKind::Socket),
            Some(libc::PROX_FDTYPE_VNODE) => {
                let vnode = macos_fd_vnode(pid, fd_i32)?;
                let file_type = vnode.mode & libc::S_IFMT;
                Ok(if file_type == libc::S_IFIFO {
                    MacOsFdKind::Fifo
                } else if file_type == libc::S_IFSOCK {
                    MacOsFdKind::Socket
                } else if file_type == libc::S_IFCHR {
                    MacOsFdKind::Char
                } else if file_type == libc::S_IFREG {
                    MacOsFdKind::Regular
                } else {
                    MacOsFdKind::Other
                })
            }
            _ => Ok(MacOsFdKind::Other),
        }
    }

    /// Synthetic `/proc/<pid>/fd/<fd>` target string on macOS: vnode path (e.g. `/dev/ttys003`, `/dev/null`, file path),
    /// or `pipe:[fd]` / `socket:[fd]` / `anon_inode:[fdtype]` for non-vnode descriptors.
    pub fn macos_fd_link(pid: u32, fd: i32) -> io::Result<String> {
        if fd < 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, "invalid fd"));
        }
        let fds = macos_list_fds(pid)?;
        let Some((_, fdtype)) = fds.into_iter().find(|&(num, _)| num == fd) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "fd not open"));
        };
        match libc::c_int::try_from(fdtype).ok() {
            Some(libc::PROX_FDTYPE_VNODE) => {
                let vnode = macos_fd_vnode(pid, fd)?;
                if vnode.path.is_empty() {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "vnode has no path"));
                }
                Ok(vnode.path)
            }
            Some(libc::PROX_FDTYPE_PIPE) => Ok(format!("pipe:[{fd}]")),
            Some(libc::PROX_FDTYPE_SOCKET) => Ok(format!("socket:[{fd}]")),
            _ => Ok(format!("anon_inode:[{fdtype}]")),
        }
    }

    /// List open vnode file descriptor numbers of `pid` in ascending numeric order (for Codex rollout discovery).
    pub fn macos_vnode_fds(pid: u32) -> io::Result<Vec<i32>> {
        let mut fds: Vec<i32> = macos_list_fds(pid)?
            .into_iter()
            .filter(|&(_, fdtype)| libc::c_int::try_from(fdtype).ok() == Some(libc::PROX_FDTYPE_VNODE))
            .map(|(fd, _)| fd)
            .collect();
        fds.sort_unstable();
        fds.dedup();
        Ok(fds)
    }

    /// Resolve the filesystem path of one open vnode file descriptor on macOS.
    pub fn macos_fd_vnode_path(pid: u32, fd: i32) -> io::Result<String> {
        macos_fd_vnode_path_and_flags(pid, fd).map(|(path, _)| path)
    }

    /// Resolve the filesystem path and `fi_openflags` (`O_ACCMODE` etc.) of one open vnode descriptor on macOS.
    pub fn macos_fd_vnode_path_and_flags(pid: u32, fd: i32) -> io::Result<(String, u32)> {
        let vnode = macos_fd_vnode(pid, fd)?;
        if vnode.path.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "vnode has no path"));
        }
        Ok((vnode.path, vnode.openflags))
    }
}

#[cfg(target_os = "macos")]
pub use macos_proc::{
    macos_bsdinfo, macos_cwd, macos_fd_kind, macos_fd_link, macos_fd_vnode_path,
    macos_fd_vnode_path_and_flags, macos_list_all_pids, macos_list_pids_for_uid, macos_pid_exists,
    macos_pidpath, macos_procargs2, macos_vnode_fds, MacOsFdKind, MacOsProcInfo,
};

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

/// Whether any process currently holds `pid` (`kill(pid, 0) == 0 || EPERM`). Deliberately wider
/// than incarnation checks: a zero or out-of-range PID is refused (`false`).
#[allow(unsafe_code)]
pub fn pid_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 probes existence of a single positive pid without delivering a signal.
    if unsafe { libc::kill(raw, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The process's `(starttime, session_id)`, or `None` when gone, unreadable, or a zombie/dead process.
#[cfg(target_os = "linux")]
pub fn process_life_sid(pid: u32) -> Option<(u64, i64)> {
    let raw = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end = raw.iter().rposition(|&b| b == b')')?;
    let rest = raw.get(end + 1..)?;
    let fields: Vec<&[u8]> = rest
        .split(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    if matches!(*fields.first()?, b"Z" | b"X" | b"x") {
        return None;
    }
    let sid = std::str::from_utf8(fields.get(3)?).ok()?.parse().ok()?;
    let start = std::str::from_utf8(fields.get(19)?).ok()?.parse().ok()?;
    Some((start, sid))
}

/// Parse environment `KEY=VAL` pairs from a macOS `KERN_PROCARGS2` buffer:
/// `[argc: i32][exec_path\0][\0 padding][argv[0..argc]\0][envp[0..]\0]`.
/// Fails closed (`InvalidData`) on truncated or malformed input.
#[cfg(any(target_os = "macos", test))]
fn parse_macos_procargs2_env(buf: &[u8]) -> io::Result<Vec<(String, String)>> {
    let int_len = std::mem::size_of::<i32>();
    let argc_bytes: [u8; 4] = buf
        .get(..int_len)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated KERN_PROCARGS2 argc"))?;
    let argc = i32::from_ne_bytes(argc_bytes);
    if argc < 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "negative KERN_PROCARGS2 argc"));
    }

    // Skip NUL-terminated exec_path.
    let mut pos = int_len;
    let exec_nul = buf
        .get(pos..)
        .and_then(|s| s.iter().position(|&b| b == 0))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unterminated KERN_PROCARGS2 exec_path"))?;
    pos += exec_nul + 1;

    // Skip alignment NUL padding after exec_path.
    while pos < buf.len() && buf[pos] == 0 {
        pos += 1;
    }

    // Skip argc NUL-terminated argv entries.
    for _ in 0..argc {
        if pos >= buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated KERN_PROCARGS2 argv"));
        }
        let rel = buf[pos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unterminated KERN_PROCARGS2 argv entry"))?;
        pos += rel + 1;
    }

    // Parse NUL-terminated envp entries until the empty-string/padding sentinel or buffer end.
    let mut env = Vec::new();
    while pos < buf.len() {
        let rel = buf[pos..]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unterminated KERN_PROCARGS2 envp entry"))?;
        if rel == 0 {
            break;
        }
        let row = &buf[pos..pos + rel];
        if let Some(eq) = row.iter().position(|&b| b == b'=') {
            let name = String::from_utf8_lossy(&row[..eq]).into_owned();
            let value = String::from_utf8_lossy(&row[eq + 1..]).into_owned();
            env.push((name, value));
        }
        pos += rel + 1;
    }
    Ok(env)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_macos_bsdinfo(pid: u32) -> io::Result<libc::proc_bsdinfo> {
    let raw_pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid pid"))?;
    // SAFETY: proc_bsdinfo is plain C data; clearing thread-local errno via __error() ensures
    // a 0 return with no error does not inherit a stale errno.
    let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
    let expected = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let (rc, errno) = unsafe {
        let err_ptr = libc::__error();
        *err_ptr = 0;
        let rc = libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            expected,
        );
        (rc, *err_ptr)
    };
    if rc <= 0 {
        if errno == 0 || errno == libc::ESRCH {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        if errno == libc::EPERM || errno == libc::EACCES {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        return Err(io::Error::from_raw_os_error(errno));
    }
    if rc != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected PROC_PIDTBSDINFO record size",
        ));
    }
    Ok(info)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_macos_cwd(raw_pid: libc::pid_t) -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // SAFETY: proc_vnodepathinfo is plain C data and zero-initializable; proc_pidinfo writes into the live struct.
    let mut vpi: libc::proc_vnodepathinfo = unsafe { zeroed() };
    let expected = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let (rc, errno) = unsafe {
        let err_ptr = libc::__error();
        *err_ptr = 0;
        let rc = libc::proc_pidinfo(
            raw_pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut vpi as *mut libc::proc_vnodepathinfo).cast(),
            expected,
        );
        (rc, *err_ptr)
    };
    if rc <= 0 {
        if errno == 0 || errno == libc::ESRCH {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        if errno == libc::EPERM || errno == libc::EACCES {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        return Err(io::Error::from_raw_os_error(errno));
    }
    if rc != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected PROC_PIDVNODEPATHINFO record size",
        ));
    }
    let bytes: Vec<u8> = vpi
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    if bytes.is_empty() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn read_macos_procargs2_env(raw_pid: libc::pid_t) -> io::Result<Vec<(String, String)>> {
    let mut argmax: libc::c_int = 0;
    let mut argmax_len = size_of::<libc::c_int>();
    let mut argmax_mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: argmax_mib has 2 valid c_int elements; argmax is a writable c_int of argmax_len bytes.
    let argmax_rc = unsafe {
        libc::sysctl(
            argmax_mib.as_mut_ptr(),
            argmax_mib.len() as libc::c_uint,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut argmax_len,
            ptr::null_mut(),
            0,
        )
    };
    let mut size = if argmax_rc == 0 && argmax > 0 {
        (argmax as usize).max(4096)
    } else {
        262_144
    };
    const MAX_PROCARGS_BYTES: usize = 16 * 1024 * 1024;
    for attempt in 0..4 {
        let mut buf = vec![0u8; size];
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, raw_pid];
        // SAFETY: mib has 3 valid c_int elements; buf has `len` writable bytes; newp is null.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            buf.truncate(len);
            return parse_macos_procargs2_env(&buf);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOMEM) if attempt < 3 && size < MAX_PROCARGS_BYTES => {
                size = size.saturating_mul(2).min(MAX_PROCARGS_BYTES);
            }
            Some(libc::EPERM | libc::EACCES) => {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Some(libc::ESRCH) => {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            _ => return Err(err),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ENOMEM))
}

/// The process's `(starttime_usec, session_id)` via `PROC_PIDTBSDINFO` and `getsid(2)`, or `None`
/// when gone, unreadable, or a zombie (`SZOMB`).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn process_life_sid(pid: u32) -> Option<(u64, i64)> {
    let raw_pid = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0)?;
    let info = read_macos_bsdinfo(pid).ok()?;
    if info.pbi_status == libc::SZOMB || info.pbi_pid != pid {
        return None;
    }
    let start = macos_start_usec(info.pbi_start_tvsec, info.pbi_start_tvusec)
        .and_then(|s| u64::try_from(s).ok())?;
    // SAFETY: getsid(2) is a read-only kernel query for a positive pid.
    let sid = unsafe { libc::getsid(raw_pid) };
    if sid < 0 {
        return None;
    }
    Some((start, i64::from(sid)))
}

/// Read a macOS process's working directory and environment, bracketed by `PROC_PIDTBSDINFO`
/// before and after to verify the same non-zombie incarnation owned by our effective UID.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn process_cwd_and_env(pid: u32) -> io::Result<(std::path::PathBuf, Vec<(String, String)>)> {
    // SAFETY: geteuid(2) is a read-only query with no pointers or failure mode.
    let my_uid = unsafe { libc::geteuid() };
    let raw_pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid pid"))?;
    let before = read_macos_bsdinfo(pid)?;
    if before.pbi_status == libc::SZOMB {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    if before.pbi_pid != pid {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "PROC_PIDTBSDINFO pid mismatch"));
    }
    if before.pbi_uid != my_uid {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let identity = (before.pbi_uid, before.pbi_start_tvsec, before.pbi_start_tvusec);

    let cwd = read_macos_cwd(raw_pid)?;
    let env = read_macos_procargs2_env(raw_pid)?;

    let after = read_macos_bsdinfo(pid)?;
    if after.pbi_status == libc::SZOMB
        || after.pbi_pid != pid
        || (after.pbi_uid, after.pbi_start_tvsec, after.pbi_start_tvusec) != identity
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process identity changed during read",
        ));
    }
    Ok((cwd, env))
}

/// Read a macOS process's environment only when its effective UID matches `uid`, bracketed by
/// `PROC_PIDTBSDINFO` before and after to guard against PID reuse.
#[cfg(target_os = "macos")]
pub fn process_env_for_uid(pid: u32, uid: u32) -> io::Result<Vec<(String, String)>> {
    let raw_pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid pid"))?;
    let before = read_macos_bsdinfo(pid)?;
    if before.pbi_status == libc::SZOMB {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    if before.pbi_pid != pid {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "PROC_PIDTBSDINFO pid mismatch"));
    }
    if before.pbi_uid != uid as libc::uid_t {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    let identity = (before.pbi_uid, before.pbi_start_tvsec, before.pbi_start_tvusec);

    let env = read_macos_procargs2_env(raw_pid)?;

    let after = read_macos_bsdinfo(pid)?;
    if after.pbi_status == libc::SZOMB
        || after.pbi_pid != pid
        || (after.pbi_uid, after.pbi_start_tvsec, after.pbi_start_tvusec) != identity
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process identity changed during read",
        ));
    }
    Ok(env)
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
        #[cfg(target_os = "linux")]
        {
            let mut armed: libc::c_int = 0;
            // SAFETY: PR_GET_PDEATHSIG writes one c_int through the pointer, which is live for the call.
            assert_eq!(unsafe { libc::prctl(libc::PR_GET_PDEATHSIG, &mut armed as *mut libc::c_int, 0, 0, 0) }, 0);
            // SAFETY: as above; disarm so the test process is left as it was.
            unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0 as libc::c_ulong, 0, 0, 0) };
            assert_eq!(armed, libc::SIGKILL);
        }
    }

    // danger: stuck: "stopped" is said and what the agent started works on, for it never hears the stop.
    /// The server blocks SIGTERM on its threads, and a program that does not reset its mask (sleep) kept that.
    #[test]
    fn a_stop_ends_what_a_session_started_from_a_thread_that_blocks_the_signal() {
        use std::io::BufRead;
        std::thread::spawn(|| {
            let _blocked = crate::signals::ControlSignals::block_before_threads().unwrap();
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "sleep 300 & echo $!; wait"]).stdout(std::process::Stdio::piped());
            let mut leader = spawn_new_session(&mut cmd).unwrap();
            let mut line = String::new();
            std::io::BufReader::new(leader.stdout.take().unwrap()).read_line(&mut line).unwrap();
            let started: u32 = line.trim().parse().unwrap();
            let born = process_starttime(leader.id()).unwrap();
            let sent = terminate_group_if_same(leader.id(), born).unwrap();
            let left = gone_within(&[leader.id(), started], Duration::from_secs(5));
            signal_group(leader.id() as i32, SIGKILL);
            let _ = leader.wait();
            assert_eq!((sent, left), (GroupSignalOutcome::Signaled, vec![]));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn macos_start_usec_packs_and_guards_overflow() {
        assert_eq!(macos_start_usec(1_700_000_000, 123_456), Some(1_700_000_000_123_456));
        assert_eq!(macos_start_usec(0, 0), Some(0));
        assert_eq!(macos_start_usec(u64::MAX, 0), None);
        assert_eq!(macos_start_usec(i64::MAX as u64 / 1_000_000 + 1, 0), None);
    }

    #[test]
    fn parse_macos_procargs2_env_parses_normal_and_rejects_malformed_buffers() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2i32.to_ne_bytes());
        buf.extend_from_slice(b"/usr/local/bin/claude\0");
        buf.extend_from_slice(&[0u8; 3]); // alignment NUL padding
        buf.extend_from_slice(b"claude\0--resume\0");
        buf.extend_from_slice(b"FLEET_CHAT_NAME=mac-seat\0");
        buf.extend_from_slice(b"EMPTY=\0");
        buf.extend_from_slice(b"COMPLEX=a=b=c\0");
        buf.extend_from_slice(b"NO_EQUALS_SKIPPED\0");
        buf.extend_from_slice(b"HOME=/mock/user\0");
        buf.extend_from_slice(b"\0APPLE_TRAILING=ignored\0");

        let parsed = parse_macos_procargs2_env(&buf).expect("valid KERN_PROCARGS2 buffer parses");
        assert_eq!(
            parsed,
            vec![
                ("FLEET_CHAT_NAME".to_owned(), "mac-seat".to_owned()),
                ("EMPTY".to_owned(), String::new()),
                ("COMPLEX".to_owned(), "a=b=c".to_owned()),
                ("HOME".to_owned(), "/mock/user".to_owned()),
            ]
        );

        // Empty envp with zero padding after exec_path and an empty argv string.
        let mut empty_env = Vec::new();
        empty_env.extend_from_slice(&2i32.to_ne_bytes());
        empty_env.extend_from_slice(b"/bin/sh\0");
        empty_env.extend_from_slice(b"sh\0\0");
        assert_eq!(parse_macos_procargs2_env(&empty_env).unwrap(), Vec::new());

        // Truncated argc (< 4 bytes).
        assert_eq!(
            parse_macos_procargs2_env(&[1, 2]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Negative argc.
        let mut neg = Vec::new();
        neg.extend_from_slice(&(-1i32).to_ne_bytes());
        neg.extend_from_slice(b"/bin/sh\0");
        assert_eq!(
            parse_macos_procargs2_env(&neg).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Unterminated exec_path.
        let mut bad_exec = Vec::new();
        bad_exec.extend_from_slice(&1i32.to_ne_bytes());
        bad_exec.extend_from_slice(b"/bin/sh");
        assert_eq!(
            parse_macos_procargs2_env(&bad_exec).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Truncated argv (fewer than argc strings).
        let mut short_argv = Vec::new();
        short_argv.extend_from_slice(&3i32.to_ne_bytes());
        short_argv.extend_from_slice(b"/bin/sh\0\0sh\0-c\0");
        assert_eq!(
            parse_macos_procargs2_env(&short_argv).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Unterminated envp entry.
        let mut bad_env = Vec::new();
        bad_env.extend_from_slice(&1i32.to_ne_bytes());
        bad_env.extend_from_slice(b"/bin/sh\0sh\0KEY=UNTERMINATED");
        assert_eq!(
            parse_macos_procargs2_env(&bad_env).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn pid_alive_and_process_life_sid_read_self_and_refuse_invalid_pids() {
        let me = std::process::id();
        assert!(pid_alive(me));
        assert!(!pid_alive(0));
        assert!(!pid_alive(u32::MAX));
        assert!(!pid_alive(999_999_999));

        let (start, sid) = process_life_sid(me).expect("self process_life_sid reads");
        assert!(start > 0);
        assert!(sid > 0);
        assert_eq!(Some(start), process_starttime(me).and_then(|s| u64::try_from(s).ok()));
        assert_eq!(process_life_sid(0), None);
        assert_eq!(process_life_sid(999_999_999), None);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_stat_identity_treats_exit_dead_and_zombie_as_gone() {
        let stat_with_state = |state: &str| {
            format!(
                "3213505 (sh) {state} 3212634 3213505 3212633 34848 3212633 4228108 26 0 0 0 0 0 0 0 20 0 1 0 33850369 0 0 18446744073709551615 0 0 0 0 0 0 0 0 0 1 0 0 17 28 0 0 0 0 0 0 0 0 0 0 0 0 15\n"
            )
            .into_bytes()
        };
        assert_eq!(parse_stat_identity(&stat_with_state("S")), Some((3213505, 33850369)));
        assert_eq!(parse_stat_identity(&stat_with_state("Z")), None, "EXIT_ZOMBIE must be treated as gone");
        assert_eq!(parse_stat_identity(&stat_with_state("X")), None, "EXIT_DEAD ('X') must be treated as gone");
        assert_eq!(parse_stat_identity(&stat_with_state("x")), None, "EXIT_DEAD ('x') must be treated as gone");
    }

    fn build_procargs2(argc: i32, exec_path: &[u8], pad_after_exec: usize, argv: &[&[u8]], pad_after_argv: usize, envp: &[&[u8]]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&argc.to_ne_bytes());
        buf.extend_from_slice(exec_path);
        buf.push(0);
        buf.extend(std::iter::repeat_n(0u8, pad_after_exec));
        for arg in argv {
            buf.extend_from_slice(arg);
            buf.push(0);
        }
        buf.extend(std::iter::repeat_n(0u8, pad_after_argv));
        for env in envp {
            buf.extend_from_slice(env);
            buf.push(0);
        }
        buf
    }

    #[test]
    fn kern_procargs2_rejects_truncated_empty_and_malformed_buffers() {
        assert_eq!(parse_kern_procargs2(&[]), None);
        assert_eq!(parse_kern_procargs2(&[1, 0, 0]), None);
        // Negative argc
        assert_eq!(parse_kern_procargs2(&(-1i32).to_ne_bytes()), None);
        // Huge argc must not panic or OOM
        let mut huge = i32::MAX.to_ne_bytes().to_vec();
        huge.extend_from_slice(b"/bin/sh\0sh\0");
        assert_eq!(parse_kern_procargs2(&huge), None);
        // Missing NUL after exec_path
        let mut no_nul = 1i32.to_ne_bytes().to_vec();
        no_nul.extend_from_slice(b"/bin/sh");
        assert_eq!(parse_kern_procargs2(&no_nul), None);
        // Truncated mid-argv (claims argc=2, only 1 present)
        let trunc_argv = build_procargs2(2, b"/bin/sh", 1, &[b"sh"], 0, &[]);
        assert_eq!(parse_kern_procargs2(&trunc_argv), None);
        // Unterminated trailing envp fragment is ignored without panic
        let mut trunc_env = build_procargs2(1, b"/bin/sh", 0, &[b"sh"], 0, &[b"OK=1"]);
        trunc_env.extend_from_slice(b"PARTIAL=no_nul");
        let parsed = parse_kern_procargs2(&trunc_env).expect("valid argv + 1 complete env must parse");
        assert_eq!(parsed.envp, vec![b"OK=1".to_vec()]);
    }

    #[test]
    #[allow(unsafe_code)]
    fn cross_platform_self_identity_and_timing_helpers_read_live_host() {
        let pid = std::process::id();
        let (comm, ppid) = process_comm_and_ppid(pid).expect("self process_comm_and_ppid reads");
        assert!(!comm.is_empty(), "self comm must be non-empty");
        assert!(ppid > 0, "self ppid must be positive, got {ppid}");
        assert_eq!(process_comm_and_ppid(0), None);
        assert_eq!(process_comm_and_ppid(999_999_999), None);

        let (pgid, sid) = own_pgid_and_sid();
        // SAFETY: getpgrp(2) and getsid(0) are read-only POSIX queries.
        let expected_pgid = u32::try_from(unsafe { libc::getpgrp() }).ok().filter(|&v| v > 0);
        let expected_sid = u32::try_from(unsafe { libc::getsid(0) }).ok().filter(|&v| v > 0);
        assert_eq!(pgid, expected_pgid);
        assert_eq!(sid, expected_sid);
        assert!(pgid.is_some_and(|v| v > 0));
        assert!(sid.is_some_and(|v| v > 0));

        let age = process_age_secs().expect("process_age_secs reads");
        assert!(age.is_finite() && (0.0..86_400.0).contains(&age), "unexpected process age: {age}");
        let started = process_started_epoch().expect("process_started_epoch reads");
        let now = crate::time::UtcTimestamp::now().expect("now").as_unix_f64();
        assert!(
            started.is_finite() && started > 1_700_000_000.0 && started <= now + 1.0,
            "unexpected process_started_epoch: {started} vs now {now}"
        );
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[allow(unsafe_code)]
    fn signal_verified_guards_self_pgid_reuse_and_targets_group_or_pid() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        assert_eq!(signal_verified(0, 1, SIGTERM).unwrap(), VerifiedSignalOutcome::RefusedSelf);
        assert_eq!(signal_verified(1, 1, SIGTERM).unwrap(), VerifiedSignalOutcome::RefusedSelf);
        let me = std::process::id();
        let (_, me_start) = process_state_and_starttime(me).expect("self starttime");
        assert_eq!(signal_verified(me, me_start, SIGTERM).unwrap(), VerifiedSignalOutcome::RefusedSelf);
        let own_pgid = unsafe { libc::getpgrp() };
        if let Ok(pg_u32) = u32::try_from(own_pgid) {
            if pg_u32 > 1 {
                assert_eq!(signal_verified(pg_u32, 1, SIGTERM).unwrap(), VerifiedSignalOutcome::RefusedSelf);
            }
        }

        // Group leader: mismatched start time -> Skipped, matching start time -> SignaledGroup.
        let mut group_child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn group leader");
        let gpid = group_child.id();
        let (_, gstart) = process_state_and_starttime(gpid).expect("group leader start");
        assert_eq!(
            signal_verified(gpid, gstart.wrapping_add(1), SIGTERM).unwrap(),
            VerifiedSignalOutcome::Skipped
        );
        #[cfg(target_os = "linux")]
        {
            assert_eq!(signal_pid_verified(gpid, gstart.wrapping_add(1), SIGTERM).unwrap(), VerifiedSignalOutcome::Skipped);
            assert_eq!(signal_pid_verified(gpid, gstart, 0).unwrap(), VerifiedSignalOutcome::SignaledPid);
        }
        assert_eq!(signal_verified(gpid, gstart, SIGTERM).unwrap(), VerifiedSignalOutcome::SignaledGroup);
        let _ = group_child.wait();

        // Non-group-leader (inherits test's pgid): matching start time -> SignaledPid (never group).
        let mut shared_child = Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn shared-group child");
        let spid = shared_child.id();
        let (_, sstart) = process_state_and_starttime(spid).expect("shared child start");
        assert_eq!(signal_verified(spid, sstart, SIGTERM).unwrap(), VerifiedSignalOutcome::SignaledPid);
        let _ = shared_child.wait();
    }

    /// danger: stuck: a child just being started carried copies of the cleaner's own open files, so a room or a trash entry
    /// read as held and stayed for an hour more.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_child_is_still_starting_until_it_is_its_own_program() {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;
        let ((mut told, tell), (wait, go)) = (std::io::pipe().unwrap(), std::io::pipe().unwrap());
        let starting = std::thread::spawn(move || {
            let mut cmd = Command::new("true");
            // SAFETY: between fork and exec the child only asks its own pid and uses its own copies of two pipes.
            #[allow(unsafe_code)]
            unsafe {
                cmd.pre_exec(move || {
                    (&tell).write_all(&std::process::id().to_ne_bytes())?;
                    (&wait).read_exact(&mut [0])
                });
            }
            cmd.status()
        });
        let mut pid = [0; 4];
        told.read_exact(&mut pid).unwrap();
        let before = still_starting(&u32::from_ne_bytes(pid).to_string());
        (&go).write_all(b"x").unwrap();
        assert!(starting.join().unwrap().unwrap().success());
        // The same program with the same words as this one, but started: only the kernel tells the two apart. It is asked
        // once it IS its own program: the kernel says forked and no program yet of every child between its spawn and its
        // exec, and the question is only what the kernel says after. What the child prints of its own words is that
        // moment, so this waits for the thing itself and never for a clock.
        let mut started = Command::new(std::env::current_exe().unwrap()).arg("--list").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let said = started.stdout.as_mut().unwrap().read(&mut [0; 4096]).unwrap_or(0);
        let after = still_starting(&started.id().to_string());
        started.kill().unwrap();
        started.wait().unwrap();
        assert!(said > 0, "the started child printed nothing, so what the kernel says of it says nothing of a program run");
        assert_eq!((before, after), (true, false));
    }
}
