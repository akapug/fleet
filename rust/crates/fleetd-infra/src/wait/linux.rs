//! The Linux `Waiter`: inotify for directories, a pidfd for a process's exit, a PSI trigger for
//! pressure, and an eventfd another thread rings — the `imp` module wait.rs re-exports on Linux.

use super::{
    note_budget_exhausted, pid_exited, poll_readable_with, readable, timeout_ms,
    watch_fd_budget, watch_fd_used, Signal, TimePollCore, WatchFdPermit, FALLBACK_POLL_INTERVAL,
};
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What a directory watch reports: an entry created, written, moved in or out, removed, or re-stamped, and the
/// directory itself going away.
const DIR_MASK: u32 = libc::IN_CREATE
    | libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

/// The inotify record header: wd, mask, cookie, len (inotify(7)).
const EVENT_HEADER: usize = 16;

enum Other {
    Exit,
    Pressure,
}

struct InotifyWaiter {
    _permit: WatchFdPermit,
    inotify: File,
    wake: Arc<File>,
    /// A watched path is held once, by both maps (and by the caller of `watch_shared`): one waiter can hold 262,144.
    dirs: HashMap<i32, Arc<Path>>,
    watched: HashMap<Arc<Path>, i32>,
    others: Vec<(File, Other, u64, WatchFdPermit)>,
    polled_exits: HashMap<libc::pid_t, Vec<u64>>,
    pending: Vec<Signal>,
    next_poll: Instant,
    buf: Vec<u8>,
}

enum Inner {
    Inotify(InotifyWaiter),
    TimePoll(TimePollCore),
}

/// The waiting side. Owned by one thread; `waker` hands others a way to end its wait.
pub struct Waiter(Inner);

#[derive(Clone)]
enum WakeInner {
    Fd(Arc<File>),
    Condvar(Arc<(Mutex<bool>, Condvar)>),
}

/// Rings a waiter from another thread: its wait returns with `Signal::Woken`.
#[derive(Clone)]
pub struct Waker(WakeInner);

impl Waker {
    pub fn wake(&self) -> io::Result<()> {
        match &self.0 {
            WakeInner::Fd(file) => match (&**file).write(&1u64.to_ne_bytes()) {
                Ok(_) => Ok(()),
                // The counter is saturated: the waiter has a ring pending already.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(e) => Err(e),
            },
            WakeInner::Condvar(pair) => {
                let mut flag = pair.0.lock().unwrap_or_else(|e| e.into_inner());
                *flag = true;
                pair.1.notify_all();
                Ok(())
            }
        }
    }
}

fn owned(fd: libc::c_int) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor to us and nothing else owns it.
    #[allow(unsafe_code)]
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    Ok(File::from(fd))
}

impl Waiter {
    /// `buffer`: bytes one read of the inotify queue takes (at least one record with a full name).
    pub fn new(buffer: usize) -> io::Result<Waiter> {
        let Some(permit) = WatchFdPermit::try_acquire(2) else {
            return Ok(Waiter(Inner::TimePoll(TimePollCore::new())));
        };
        // SAFETY: plain syscalls with flag arguments only.
        #[allow(unsafe_code)]
        let res = Self::new_inner(
            buffer,
            permit,
            || owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) }),
            || owned(unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) }),
        );
        match res {
            Ok(w) => Ok(w),
            Err(e) if crate::nofile::is_fd_exhausted(&e) => {
                note_budget_exhausted(watch_fd_used(), watch_fd_budget());
                Ok(Waiter(Inner::TimePoll(TimePollCore::new())))
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(test)]
    pub(super) fn new_with(
        buffer: usize,
        open_inotify: impl FnOnce() -> io::Result<File>,
        open_wake: impl FnOnce() -> io::Result<File>,
    ) -> io::Result<Self> {
        Self::new_inner(buffer, WatchFdPermit::zero(), open_inotify, open_wake)
    }

    fn new_inner(
        buffer: usize,
        permit: WatchFdPermit,
        open_inotify: impl FnOnce() -> io::Result<File>,
        open_wake: impl FnOnce() -> io::Result<File>,
    ) -> io::Result<Self> {
        // Own the first descriptor before opening the second; a failed open leaves neither behind.
        let inotify = open_inotify()?;
        let wake = Arc::new(open_wake()?);
        Ok(Waiter(Inner::Inotify(InotifyWaiter {
            _permit: permit,
            inotify,
            wake,
            dirs: HashMap::new(),
            watched: HashMap::new(),
            others: Vec::new(),
            polled_exits: HashMap::new(),
            pending: Vec::new(),
            next_poll: Instant::now() + FALLBACK_POLL_INTERVAL,
            buf: vec![0; buffer.max(EVENT_HEADER + libc::FILENAME_MAX as usize + 1)],
        })))
    }

    pub fn waker(&self) -> Waker {
        match &self.0 {
            Inner::Inotify(w) => Waker(WakeInner::Fd(Arc::clone(&w.wake))),
            Inner::TimePoll(t) => Waker(WakeInner::Condvar(Arc::clone(&t.wake))),
        }
    }

    /// Watch a directory (once however often it is asked). It must exist.
    pub fn watch_dir(&mut self, dir: &Path) -> io::Result<()> {
        match &mut self.0 {
            Inner::Inotify(w) => w.watch_dir(dir, || Arc::from(dir)),
            Inner::TimePoll(t) => t.watch_dir(dir),
        }
    }

    /// `watch_dir` of a name the caller holds too: it is shared, not copied.
    pub fn watch_shared(&mut self, dir: &Arc<Path>) -> io::Result<()> {
        match &mut self.0 {
            Inner::Inotify(w) => w.watch_dir(dir, || Arc::clone(dir)),
            Inner::TimePoll(t) => t.watch_dir(dir),
        }
    }

    /// Stop watching `dir`. A watched directory that moved keeps its watch under its old path; a caller that finds a
    /// different directory at that path drops it here and watches the path again.
    pub fn unwatch_dir(&mut self, dir: &Path) {
        match &mut self.0 {
            Inner::Inotify(w) => w.unwatch_dir(dir),
            Inner::TimePoll(t) => t.unwatch_dir(dir),
        }
    }

    /// Whether `dir` is watched now (a removed directory's watch ends with it).
    pub fn watching(&self, dir: &Path) -> bool {
        match &self.0 {
            Inner::Inotify(w) => w.watched.contains_key(dir),
            Inner::TimePoll(t) => t.watching(dir),
        }
    }

    /// Directory watches still registered after the events drained so far (including `IN_IGNORED`).
    pub fn watch_count(&self) -> usize {
        match &self.0 {
            Inner::Inotify(w) => w.dirs.len(),
            Inner::TimePoll(t) => t.watch_count(),
        }
    }

    /// Watch a process for its exit, answered once as `Signal::Exited(token)`.
    pub fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
        match &mut self.0 {
            Inner::Inotify(w) => w.watch_exit(pid, token),
            Inner::TimePoll(t) => t.watch_exit(pid, token),
        }
    }

    /// A PSI trigger (Documentation/accounting/psi.rst): `Signal::Pressure(token)` when tasks stalled on `resource`
    /// (cpu, memory, io) for `stall` within any `window`.
    pub fn watch_pressure(
        &mut self,
        resource: &str,
        stall: Duration,
        window: Duration,
        token: u64,
    ) -> io::Result<()> {
        match &mut self.0 {
            Inner::Inotify(w) => w.watch_pressure(resource, stall, window, token),
            Inner::TimePoll(_) => Err(io::Error::other(
                "watch fd budget reached; PSI pressure trigger unavailable",
            )),
        }
    }

    /// Wait for the next signals, at most `timeout` (None: no bound). A timed-out wait answers none; an
    /// interrupted poll retries within the remaining timeout.
    pub fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Signal>> {
        match &mut self.0 {
            Inner::Inotify(w) => w.wait(timeout),
            Inner::TimePoll(t) => t.wait(timeout),
        }
    }
}

impl InotifyWaiter {
    fn watch_dir(&mut self, dir: &Path, held: impl FnOnce() -> Arc<Path>) -> io::Result<()> {
        if self.watched.contains_key(dir) {
            return Ok(());
        }
        let c = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: a valid NUL-terminated path and our own inotify descriptor.
        #[allow(unsafe_code)]
        let wd = unsafe {
            libc::inotify_add_watch(
                self.inotify.as_raw_fd(),
                c.as_ptr(),
                DIR_MASK | libc::IN_ONLYDIR,
            )
        };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        // The kernel answers an inode it already watches with that watch: the directory moved here, so its old path
        // names nothing watched any more.
        let held = held();
        if let Some(old) = self.dirs.insert(wd, Arc::clone(&held)) {
            if old != held {
                self.watched.remove(&old);
            }
        }
        self.watched.insert(held, wd);
        Ok(())
    }

    fn unwatch_dir(&mut self, dir: &Path) {
        let Some(wd) = self.watched.remove(dir) else { return };
        if self.dirs.get(&wd).is_some_and(|held| **held == *dir) {
            self.dirs.remove(&wd);
            // SAFETY: our own inotify descriptor and a watch it returned.
            #[allow(unsafe_code)]
            unsafe {
                libc::inotify_rm_watch(self.inotify.as_raw_fd(), wd);
            }
        }
    }

    fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
        let raw = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let Some(permit) = WatchFdPermit::try_acquire(1) else {
            if pid_exited(raw) {
                self.pending.push(Signal::Exited(token));
            } else {
                self.polled_exits.entry(raw).or_default().push(token);
            }
            return Ok(());
        };
        // SAFETY: pidfd_open(2) takes a positive pid and flags and returns a new descriptor or -1.
        #[allow(unsafe_code)]
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
        match owned(fd as libc::c_int) {
            Ok(file) => {
                self.others.push((file, Other::Exit, token, permit));
                Ok(())
            }
            Err(e) if crate::nofile::is_fd_exhausted(&e) => {
                drop(permit);
                note_budget_exhausted(watch_fd_used(), watch_fd_budget());
                if pid_exited(raw) {
                    self.pending.push(Signal::Exited(token));
                } else {
                    self.polled_exits.entry(raw).or_default().push(token);
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn watch_pressure(
        &mut self,
        resource: &str,
        stall: Duration,
        window: Duration,
        token: u64,
    ) -> io::Result<()> {
        if !["cpu", "memory", "io"].contains(&resource) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Some(permit) = WatchFdPermit::try_acquire(1) else {
            return Err(io::Error::other(
                "watch fd budget reached; PSI pressure trigger unavailable",
            ));
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(Path::new("/proc/pressure").join(resource))?;
        let trigger = format!("some {} {}\0", stall.as_micros(), window.as_micros());
        file.write_all(trigger.as_bytes())?;
        self.others.push((file, Other::Pressure, token, permit));
        Ok(())
    }

    fn poll_fallback_exits(&mut self, out: &mut Vec<Signal>) {
        let mut gone = Vec::new();
        for (&pid, tokens) in &self.polled_exits {
            if pid_exited(pid) {
                for &tok in tokens {
                    out.push(Signal::Exited(tok));
                }
                gone.push(pid);
            }
        }
        for pid in gone {
            self.polled_exits.remove(&pid);
        }
        self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
    }

    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Signal>> {
        let mut out = std::mem::take(&mut self.pending);
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
        loop {
            let step_timeout = if !out.is_empty() {
                Some(Duration::ZERO)
            } else {
                let until_deadline = match (timeout, deadline) {
                    (None, _) => None,
                    (Some(_), Some(end)) => Some(end.saturating_duration_since(Instant::now())),
                    (Some(d), None) => Some(d),
                };
                if self.polled_exits.is_empty() {
                    until_deadline
                } else {
                    let until_poll = self.next_poll.saturating_duration_since(Instant::now());
                    Some(until_deadline.map_or(until_poll, |d| d.min(until_poll)))
                }
            };

            let mut fds = vec![
                pollfd(&self.inotify, libc::POLLIN),
                pollfd(&self.wake, libc::POLLIN),
            ];
            for (file, kind, _, _) in &self.others {
                fds.push(pollfd(
                    file,
                    match kind {
                        Other::Exit => libc::POLLIN,
                        Other::Pressure => libc::POLLPRI,
                    },
                ));
            }
            let ready = poll_readable_with(step_timeout, |remaining| {
                for fd in &mut fds {
                    fd.revents = 0;
                }
                // SAFETY: `fds` is a live array of `fds.len()` pollfd records.
                #[allow(unsafe_code)]
                let n = unsafe {
                    libc::poll(
                        fds.as_mut_ptr(),
                        fds.len() as libc::nfds_t,
                        timeout_ms(remaining),
                    )
                };
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(n > 0)
            })?;

            if ready {
                if fds[0].revents != 0 {
                    self.drain_inotify(&mut out)?;
                }
                if fds[1].revents != 0 {
                    let mut count = [0u8; 8];
                    match (&*self.wake).read(&mut count) {
                        Ok(_) => out.push(Signal::Woken),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e),
                    }
                }
                let mut gone = Vec::new();
                for (i, fd) in fds[2..].iter().enumerate() {
                    if fd.revents == 0 {
                        continue;
                    }
                    let (_, kind, token, _) = &self.others[i];
                    match kind {
                        Other::Exit => {
                            out.push(Signal::Exited(*token));
                            gone.push(i);
                        }
                        Other::Pressure if fd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 => {
                            gone.push(i)
                        }
                        Other::Pressure => out.push(Signal::Pressure(*token)),
                    }
                }
                for i in gone.into_iter().rev() {
                    self.others.remove(i);
                }
            }

            if !self.polled_exits.is_empty() && Instant::now() >= self.next_poll {
                self.poll_fallback_exits(&mut out);
            }
            if !out.is_empty() || self.polled_exits.is_empty() || timeout == Some(Duration::ZERO) {
                return Ok(out);
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok(out);
            }
        }
    }

    fn drain_inotify(&mut self, out: &mut Vec<Signal>) -> io::Result<()> {
        loop {
            let n = match (&self.inotify).read(&mut self.buf) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            let mut at = 0;
            while at + EVENT_HEADER <= n {
                let word = |k: usize| {
                    let b = &self.buf[at + 4 * k..at + 4 * k + 4];
                    u32::from_ne_bytes([b[0], b[1], b[2], b[3]])
                };
                let (wd, mask, len) = (word(0) as i32, word(1), word(3) as usize);
                let Some(end) = at
                    .checked_add(EVENT_HEADER)
                    .and_then(|x| x.checked_add(len))
                else {
                    break;
                };
                let name = &self.buf[at + EVENT_HEADER..end.min(n)];
                at = end;
                if mask & libc::IN_Q_OVERFLOW != 0 {
                    out.push(Signal::Overflow);
                    continue;
                }
                let Some(dir) = self.dirs.get(&wd).cloned() else {
                    continue;
                };
                if mask & libc::IN_IGNORED != 0 {
                    self.dirs.remove(&wd);
                    if self.watched.get(&dir) == Some(&wd) {
                        self.watched.remove(&dir);
                    }
                }
                let name = name.split(|b| *b == 0).next().unwrap_or_default();
                // A create or a modify is the writer still going. The close (and a directory appearing) is the event.
                let settled = mask
                    & (libc::IN_CLOSE_WRITE
                        | libc::IN_MOVED_TO
                        | libc::IN_MOVED_FROM
                        | libc::IN_DELETE
                        | libc::IN_ATTRIB
                        | libc::IN_DELETE_SELF
                        | libc::IN_MOVE_SELF
                        | libc::IN_ISDIR
                        | libc::IN_IGNORED)
                    != 0;
                out.push(Signal::Dir {
                    dir: dir.to_path_buf(),
                    name: (!name.is_empty()).then(|| OsStr::from_bytes(name).to_os_string()),
                    settled,
                });
            }
        }
    }
}

/// The inotify descriptor (or `-1` when in 0-FD time-polling fallback, which `poll(2)` safely ignores): a caller
/// that waits on it beside descriptors of its own (`readable`) drains it with `wait(Some(Duration::ZERO))`.
impl AsRawFd for Waiter {
    fn as_raw_fd(&self) -> RawFd {
        match &self.0 {
            Inner::Inotify(w) => w.inotify.as_raw_fd(),
            Inner::TimePoll(_) => -1,
        }
    }
}

#[allow(unsafe_code)]
pub fn wait_gone(pid: u32, timeout: Option<Duration>) -> io::Result<bool> {
    let raw = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&p| p > 0)
        .ok_or(io::ErrorKind::InvalidInput)?;
    // SAFETY: pidfd_open(2) takes a positive pid and flags and returns a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(true)
        } else {
            Err(err)
        };
    }
    let file = owned(fd as libc::c_int)?;
    let fds = [file.as_raw_fd()];
    let ready = readable(&fds, timeout)?;
    drop(file);
    Ok(!ready.is_empty())
}

fn pollfd(file: &File, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: file.as_raw_fd(),
        events,
        revents: 0,
    }
}
