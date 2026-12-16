//! Owned Linux command sessions, not a sandbox or an arbitrary process API.
//!
//! Requires pidfd process-group signaling (Linux 6.9+ or a backport). No
//! numerical PID/PGID is accepted or signaled. A successful wait means the
//! direct child was reaped and the original group no longer exists. Descendants
//! that leave that group (for example through `setsid` or `setpgid`) are
//! outside the contract; use this with trusted commands that keep their
//! workers in the initial group. A deadline first sends SIGTERM to the owned
//! group and waits a bounded grace for the leader before SIGKILL, matching
//! gen3's managed runners. The caller must not
//! install a competing child reaper or change SIGCHLD's waitability policy.

use crate::time::Deadline;
use std::ffi::OsString;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);
const HANDOFF_LIMIT: Duration = Duration::from_secs(5);
const TERM_GRACE: Duration = Duration::from_secs(5);
const READY: u8 = 1;

fn term_grace(now: Instant, clean_until: Deadline) -> Duration {
    // Keep at least half of the remaining cleanup budget for escalation,
    // reaping and proof of group disappearance, even with a short budget.
    let remaining = clean_until.instant().saturating_duration_since(now);
    TERM_GRACE.min(remaining / 2)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Exited(ExitStatus),
    TimedOut(ExitStatus),
}

/// Sole owner of a command launched here, and its original process group.
///
/// Call `wait` to get a checked result. On drop, cleanup is best effort: send
/// SIGKILL to the owned group and attempt to reap the direct child, without
/// waiting for group disappearance or reporting cleanup success.
#[must_use = "wait for verified process cleanup"]
pub struct ManagedProcess {
    pidfd: Option<OwnedFd>,
    status: Option<ExitStatus>,
    timed_out: bool,
    complete: bool,
}

impl ManagedProcess {
    /// Exec a fixed program and literal arguments, inheriting the environment,
    /// directory, stdout and stderr, with closed input (`/dev/null`). No shell
    /// or caller-specified pre-exec hook is inserted. Launch reports exec and
    /// setup errors but is not bounded by the subsequent wait deadlines.
    pub fn spawn(program: &Path, args: &[OsString]) -> io::Result<Self> {
        Self::spawn_with_group_probe(program, args, |fd| group_signal(fd, 0))
    }

    fn spawn_with_group_probe(
        program: &Path,
        args: &[OsString],
        probe: impl FnOnce(BorrowedFd<'_>) -> io::Result<bool>,
    ) -> io::Result<Self> {
        if !program.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "managed program must be absolute",
            ));
        }
        require_waitable_children()?;
        let (parent, child) = UnixStream::pair()?;
        if parent.as_raw_fd() <= 2 || child.as_raw_fd() <= 2 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "managed launch requires open standard descriptors",
            ));
        }
        for end in [&parent, &child] {
            end.set_read_timeout(Some(HANDOFF_LIMIT))?;
            end.set_write_timeout(Some(HANDOFF_LIMIT))?;
        }
        let parent_raw = parent.as_raw_fd();
        // Command::spawn waits for exec; receive and acknowledge custody on this
        // thread before allowing the pre-exec child to return and run the program.
        let pidfd = thread::scope(|scope| {
            let launch = thread::Builder::new().spawn_scoped(scope, move || {
                let mut command = Command::new(program);
                command.args(args).stdin(Stdio::null());
                install_session_hook(&mut command, child, parent_raw);
                command.spawn()
            })?;
            let mut group_probe_failed = false;
            let custody = receive_pidfd(&parent).and_then(|fd| {
                // The child is a session leader and cannot exec until this ACK.
                // Probe here so the parent can report the syscall's exact failure.
                let supported = check_group_probe(probe(fd.as_fd()));
                group_probe_failed = supported.is_err();
                supported?;
                send_ack(parent.as_fd())?;
                Ok(fd)
            });
            if custody.is_err() {
                // Wake pre-exec without freeing the descriptor number before
                // fork: the child hook must close exactly its inherited copy.
                let _ = parent.shutdown(std::net::Shutdown::Both);
            }
            match (
                launch.join().expect("managed launch thread panicked"),
                custody,
            ) {
                (Ok(_), Ok(fd)) => Ok(fd),
                (Err(_), Err(error)) if group_probe_failed => Err(error),
                (Err(error), _) => Err(error), // includes missing executable and failed pre-exec setup
                (Ok(mut child), Err(error)) => {
                    // The ACK was never sent, so the executable could not run.
                    // An externally killed pre-exec child can look like exec EOF.
                    child.wait()?;
                    Err(error)
                }
            }
        })?;
        Ok(Self {
            pidfd: Some(pidfd),
            status: None,
            timed_out: false,
            complete: false,
        })
    }

    /// Observe exit until `run_until`, then finish reaping and verifying group
    /// disappearance by `clean_until`. Each poll observes exit before expiry;
    /// once timeout is chosen it is sticky even if the child exits on its own.
    /// Surviving group members are killed on normal exit as well as timeout.
    ///
    /// Errors keep the handle. A cleanup deadline expiring is not a successful
    /// timeout: uninterruptible tasks, unreaped descendant zombies or members
    /// the caller cannot signal can prevent verification. Retry with a later
    /// cleanup deadline, or drop for best effort. A successful wait is repeatable.
    pub fn wait(&mut self, run_until: Deadline, clean_until: Deadline) -> io::Result<Outcome> {
        if clean_until.instant() < run_until.instant() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cleanup deadline precedes run deadline",
            ));
        }
        let fd = self
            .pidfd
            .as_ref()
            .expect("managed handle owns its pidfd")
            .as_fd();
        while self.status.is_none() && !self.timed_out {
            self.status = wait_status(fd, libc::WNOHANG)?;
            if self.status.is_some() {
                break;
            }
            if run_until.is_expired() {
                self.timed_out = true;
            } else {
                thread::sleep(POLL.min(run_until.remaining()));
            }
        }
        if !self.complete {
            // Gen3's managed runners give the owned group a bounded SIGTERM
            // window before SIGKILL (scripts/builders_runner.py:129-138;
            // land/pushhook/pushtests.py:4280-4291). The window bounds the
            // leader's exit; surviving group members still get SIGKILL before
            // the cleanup proof below.
            if self.timed_out && group_signal(fd, libc::SIGTERM)? {
                let now = Instant::now();
                let term_deadline = Deadline::from_start(now, term_grace(now, clean_until))
                    .expect("the TERM deadline is bounded by the cleanup deadline");
                while self.status.is_none() && !term_deadline.is_expired() {
                    self.status = wait_status(fd, libc::WNOHANG)?;
                    if self.status.is_some() {
                        break;
                    }
                    thread::sleep(
                        POLL.min(term_deadline.remaining())
                            .min(clean_until.remaining()),
                    );
                }
            }
            group_signal(fd, libc::SIGKILL)?;
            loop {
                if self.status.is_none() {
                    self.status = wait_status(fd, libc::WNOHANG)?;
                }
                if self.status.is_some() && !group_signal(fd, 0)? {
                    self.complete = true;
                    break;
                }
                if clean_until.is_expired() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "owned process group cleanup not verified",
                    ));
                }
                thread::sleep(POLL.min(clean_until.remaining()));
            }
        }
        let status = self.status.expect("completion includes direct child reap");
        Ok(if self.timed_out {
            Outcome::TimedOut(status)
        } else {
            Outcome::Exited(status)
        })
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        let Some(fd) = self.pidfd.take() else { return };
        let dispatched = group_signal(fd.as_fd(), libc::SIGKILL).is_ok();
        if self.status.is_none()
            && matches!(wait_status(fd.as_fd(), libc::WNOHANG), Ok(None))
            && dispatched
        {
            // A dying task may remain stuck in the kernel. Don't block the
            // dropping thread; even this backstop waits only on the owned fd.
            let _ = thread::Builder::new().spawn(move || {
                let _ = wait_status(fd.as_fd(), 0);
            });
        }
    }
}

/// Check the current Linux SIGCHLD disposition without changing it. Call before
/// spawning a child that must remain waitable. This cannot detect a competing
/// waiter or a subsequent change to the disposition.
#[allow(unsafe_code)]
pub fn require_waitable_children() -> io::Result<()> {
    // SAFETY: a null input queries SIGCHLD without altering process state; old
    // is writable storage for the kernel response.
    let mut old: libc::sigaction = unsafe { zeroed() };
    if unsafe { libc::sigaction(libc::SIGCHLD, ptr::null(), &mut old) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if old.sa_sigaction == libc::SIG_IGN || old.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "SIGCHLD automatically reaps managed children",
        ));
    }
    Ok(())
}

#[allow(unsafe_code)]
fn install_session_hook(command: &mut Command, child: UnixStream, parent: RawFd) {
    // SAFETY: this post-fork hook uses only async-signal-safe operations on
    // private inherited descriptors and stack buffers. OwnedFd's drop closes
    // the temporary pidfd. No allocator, lock, formatting or unwinding.
    unsafe {
        command.pre_exec(move || {
            libc::close(parent); // child's copy, not the parent's descriptor
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            restore_control_signals()?;
            let raw = libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0u32);
            if raw == -1 {
                return Err(io::Error::last_os_error());
            }
            let pidfd = OwnedFd::from_raw_fd(raw as RawFd);
            send_pidfd(child.as_fd(), pidfd.as_fd())?;
            let mut ack = 0u8;
            let n = retry_syscall(|| {
                libc::recv(child.as_raw_fd(), (&mut ack as *mut u8).cast(), 1, 0)
            })?;
            if n != 1 || ack != READY {
                return Err(io::Error::from_raw_os_error(libc::ECONNABORTED));
            }
            Ok(())
        });
    }
}

#[allow(unsafe_code)]
fn restore_control_signals() -> io::Result<()> {
    // SAFETY: valid signals and initialized, writable signal structures. Only
    // the post-fork child runs this; unrelated inherited mask bits stay set.
    unsafe {
        let mut action: libc::sigaction = zeroed();
        let mut mask: libc::sigset_t = zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        if libc::sigemptyset(&mut action.sa_mask) != 0 || libc::sigemptyset(&mut mask) != 0 {
            return Err(io::Error::last_os_error());
        }
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            if libc::sigaction(sig, &action, ptr::null_mut()) != 0
                || libc::sigaddset(&mut mask, sig) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn check_group_probe(probe: io::Result<bool>) -> io::Result<()> {
    match probe {
        Ok(true) => Ok(()),
        Ok(false) => Err(io::Error::from_raw_os_error(libc::ESRCH)),
        Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS)) => {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "kernel lacks pidfd process-group signaling (requires Linux 6.9+ or a backport)",
            ))
        }
        Err(error) => Err(error),
    }
}

// Kernel pid identity from the newly made session leader; PIDFD_SIGNAL_PROCESS_GROUP
// addresses that identity as PGID even after the leader is reaped. A held fd
// cannot retarget if its numerical PID is later reassigned.
#[allow(unsafe_code)]
fn group_signal(fd: BorrowedFd<'_>, sig: libc::c_int) -> io::Result<bool> {
    // SAFETY: borrowed pidfd stays open, and a null siginfo is the kernel's
    // standard signal form. No bare PID or signal outside this private seam.
    match retry_syscall(|| unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig,
            ptr::null::<libc::siginfo_t>(),
            libc::PIDFD_SIGNAL_PROCESS_GROUP,
        ) as libc::ssize_t
    }) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(false),
        Err(e) => Err(e),
    }
}

#[allow(unsafe_code)]
fn wait_status(fd: BorrowedFd<'_>, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
    // SAFETY: pidfd is live and info is writable; examine the SIGCHLD fields
    // only after a successful call that reported a child exit.
    unsafe {
        let mut info: libc::siginfo_t = zeroed();
        retry_syscall(|| {
            libc::waitid(
                libc::P_PIDFD,
                fd.as_raw_fd() as libc::id_t,
                &mut info,
                libc::WEXITED | options,
            ) as libc::ssize_t
        })?;
        if info.si_pid() == 0 {
            return Ok(None);
        }
        let status = info.si_status();
        let raw = match info.si_code {
            libc::CLD_EXITED => status << 8,
            libc::CLD_KILLED => status,
            libc::CLD_DUMPED => status | 0x80,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        Ok(Some(ExitStatus::from_raw(raw)))
    }
}

// These helpers transfer exactly one CLOEXEC descriptor over a private socket.
// Only the fixed post-fork hook can send it; the workload has not exec'd yet.
const FD_SIZE: libc::c_uint = size_of::<RawFd>() as libc::c_uint;
// SAFETY: CMSG_SPACE is pure alignment arithmetic with this constant input.
#[allow(unsafe_code)]
const CONTROL_WORDS: usize = unsafe { libc::CMSG_SPACE(FD_SIZE) as usize } / size_of::<usize>();

#[allow(unsafe_code)]
fn send_pidfd(sock: BorrowedFd<'_>, fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut byte = READY;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    // SAFETY: CMSG_SPACE gives storage length, rounded to usize alignment.
    // Header and integer data fit in it; the message borrows both live buffers.
    unsafe {
        let mut storage = [0usize; CONTROL_WORDS];
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = storage.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(FD_SIZE) as _;
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_len = libc::CMSG_LEN(FD_SIZE) as _;
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        libc::CMSG_DATA(header)
            .cast::<RawFd>()
            .write(fd.as_raw_fd());
        if retry_syscall(|| libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL))? != 1 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}

#[allow(unsafe_code)]
fn receive_pidfd(sock: &UnixStream) -> io::Result<OwnedFd> {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    // SAFETY: aligned writable control and payload storage, sized for exactly
    // the private peer's one descriptor. Install CLOEXEC atomically at receive.
    unsafe {
        let mut storage = [0usize; CONTROL_WORDS];
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = storage.as_mut_ptr().cast();
        // Limit the receive length to one fd, excluding room in the padding.
        msg.msg_controllen = libc::CMSG_LEN(FD_SIZE) as _;
        let n =
            retry_syscall(|| libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC))?;
        let header = libc::CMSG_FIRSTHDR(&msg);
        let fd = if !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
            && (*header).cmsg_len as usize == libc::CMSG_LEN(FD_SIZE) as usize
        {
            Some(OwnedFd::from_raw_fd(
                libc::CMSG_DATA(header).cast::<RawFd>().read(),
            ))
        } else {
            None
        };
        if n != 1 || byte != READY || msg.msg_flags & libc::MSG_CTRUNC != 0 || fd.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "managed launch did not transfer pidfd custody",
            ));
        }
        Ok(fd.unwrap())
    }
}

#[allow(unsafe_code)]
fn send_ack(sock: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: the one-byte buffer and borrowed socket stay live for send.
    if retry_syscall(|| unsafe {
        libc::send(
            sock.as_raw_fd(),
            (&READY as *const u8).cast(),
            1,
            libc::MSG_NOSIGNAL,
        )
    })? != 1
    {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

fn retry_syscall(mut call: impl FnMut() -> libc::ssize_t) -> io::Result<libc::ssize_t> {
    loop {
        let n = call();
        if n != -1 {
            return Ok(n);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests;
