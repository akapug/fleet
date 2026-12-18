//! Waiting on the kernel's change signals, with no wakeup at rest: on Linux, inotify for directories (and the files in
//! them), a pidfd for a process's exit, a PSI trigger for pressure, and an eventfd another thread rings; on macOS,
//! kqueue(2) with O_EVTONLY vnode watches (directory plus bounded child regular files for in-place appends),
//! EVFILT_PROC for process exit, and a self-pipe another thread rings. One blocking wait covers them all, with the
//! caller's timeout; `None` waits until something happens. What a signal means is the caller's.
//!
//! A file is watched through its directory, so a file that does not exist yet, or is replaced by a rename (every atomic
//! write), is still seen; the caller matches the entry name.

use std::ffi::OsString;
use std::io;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// One change the kernel reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signal {
    /// Something changed in a watched directory: the entry's name, or None for the directory itself.
    /// `settled` is false only while a file is still being written (create or modify). The close, a move, a
    /// delete, an attribute change, and a directory appearing are settled: one of those is the event.
    Dir {
        dir: PathBuf,
        name: Option<OsString>,
        settled: bool,
    },
    /// The kernel's queue overflowed: every watched directory may have changed.
    Overflow,
    /// A watched process exited; its watch is gone.
    Exited(u64),
    /// A pressure trigger crossed its threshold.
    Pressure(u64),
    /// Another thread rang the waker.
    Woken,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{poll_readable_with, readable, timeout_ms, Signal};
    use std::collections::HashMap;
    use std::ffi::{CString, OsStr};
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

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

    /// The waiting side. Owned by one thread; `waker` hands others a way to end its wait.
    pub struct Waiter {
        inotify: File,
        wake: Arc<File>,
        dirs: HashMap<i32, PathBuf>,
        watched: HashMap<PathBuf, i32>,
        others: Vec<(File, Other, u64)>,
        buf: Vec<u8>,
    }

    /// Rings a waiter from another thread: its wait returns with `Signal::Woken`.
    #[derive(Clone)]
    pub struct Waker(Arc<File>);

    impl Waker {
        pub fn wake(&self) -> io::Result<()> {
            match (&*self.0).write(&1u64.to_ne_bytes()) {
                Ok(_) => Ok(()),
                // The counter is saturated: the waiter has a ring pending already.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(e) => Err(e),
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
            // SAFETY: plain syscalls with flag arguments only.
            #[allow(unsafe_code)]
            Self::new_with(
                buffer,
                || owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) }),
                || owned(unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) }),
            )
        }

        pub(super) fn new_with(
            buffer: usize,
            open_inotify: impl FnOnce() -> io::Result<File>,
            open_wake: impl FnOnce() -> io::Result<File>,
        ) -> io::Result<Self> {
            // Own the first descriptor before opening the second; a failed open leaves neither behind.
            Ok(Waiter {
                inotify: open_inotify()?,
                wake: Arc::new(open_wake()?),
                dirs: HashMap::new(),
                watched: HashMap::new(),
                others: Vec::new(),
                buf: vec![0; buffer.max(EVENT_HEADER + libc::FILENAME_MAX as usize + 1)],
            })
        }

        pub fn waker(&self) -> Waker {
            Waker(Arc::clone(&self.wake))
        }

        /// Watch a directory (once however often it is asked). It must exist.
        pub fn watch_dir(&mut self, dir: &Path) -> io::Result<()> {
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
            if let Some(old) = self.dirs.insert(wd, dir.to_path_buf()) {
                if old != dir {
                    self.watched.remove(&old);
                }
            }
            self.watched.insert(dir.to_path_buf(), wd);
            Ok(())
        }

        /// Stop watching `dir`. A watched directory that moved keeps its watch under its old path; a caller that finds a
        /// different directory at that path drops it here and watches the path again.
        pub fn unwatch_dir(&mut self, dir: &Path) {
            let Some(wd) = self.watched.remove(dir) else { return };
            if self.dirs.get(&wd).map(PathBuf::as_path) == Some(dir) {
                self.dirs.remove(&wd);
                // SAFETY: our own inotify descriptor and a watch it returned.
                #[allow(unsafe_code)]
                unsafe {
                    libc::inotify_rm_watch(self.inotify.as_raw_fd(), wd);
                }
            }
        }

        /// Whether `dir` is watched now (a removed directory's watch ends with it).
        pub fn watching(&self, dir: &Path) -> bool {
            self.watched.contains_key(dir)
        }

        /// Directory watches still registered after the events drained so far (including `IN_IGNORED`).
        pub fn watch_count(&self) -> usize {
            self.dirs.len()
        }

        /// Watch a process for its exit, answered once as `Signal::Exited(token)`.
        pub fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
            let raw = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0).ok_or(io::ErrorKind::InvalidInput)?;
            // SAFETY: pidfd_open(2) takes a positive pid and flags and returns a new descriptor or -1.
            #[allow(unsafe_code)]
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
            self.others.push((owned(fd as libc::c_int)?, Other::Exit, token));
            Ok(())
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
            if !["cpu", "memory", "io"].contains(&resource) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(Path::new("/proc/pressure").join(resource))?;
            let trigger = format!("some {} {}\0", stall.as_micros(), window.as_micros());
            file.write_all(trigger.as_bytes())?;
            self.others.push((file, Other::Pressure, token));
            Ok(())
        }

        /// Wait for the next signals, at most `timeout` (None: no bound). A timed-out wait answers none; an
        /// interrupted poll retries within the remaining timeout.
        pub fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Signal>> {
            let mut fds = vec![
                pollfd(&self.inotify, libc::POLLIN),
                pollfd(&self.wake, libc::POLLIN),
            ];
            for (file, kind, _) in &self.others {
                fds.push(pollfd(
                    file,
                    match kind {
                        Other::Exit => libc::POLLIN,
                        Other::Pressure => libc::POLLPRI,
                    },
                ));
            }
            let ready = poll_readable_with(timeout, |remaining| {
                for fd in &mut fds {
                    fd.revents = 0;
                }
                // SAFETY: `fds` is a live array of `fds.len()` pollfd records.
                #[allow(unsafe_code)]
                let n = unsafe {
                    libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms(remaining))
                };
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(n > 0)
            })?;
            if !ready {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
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
                let (_, kind, token) = &self.others[i];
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
            Ok(out)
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
                    let Some(end) = at.checked_add(EVENT_HEADER).and_then(|x| x.checked_add(len)) else { break; };
                    let name = &self.buf[at + EVENT_HEADER..end.min(n)];
                    at = end;
                    if mask & libc::IN_Q_OVERFLOW != 0 { out.push(Signal::Overflow); continue; }
                    let Some(dir) = self.dirs.get(&wd).cloned() else { continue; };
                    if mask & libc::IN_IGNORED != 0 {
                        self.dirs.remove(&wd);
                        if self.watched.get(&dir) == Some(&wd) { self.watched.remove(&dir); }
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
                        dir,
                        name: (!name.is_empty()).then(|| OsStr::from_bytes(name).to_os_string()),
                        settled,
                    });
                }
            }
        }
    }

    /// The inotify descriptor: a caller that waits on it beside descriptors of its own (`readable`) drains it with
    /// `wait(Some(Duration::ZERO))`.
    impl AsRawFd for Waiter {
        fn as_raw_fd(&self) -> RawFd {
            self.inotify.as_raw_fd()
        }
    }

    #[allow(unsafe_code)]
    pub fn wait_gone(pid: u32, timeout: Option<Duration>) -> io::Result<bool> {
        let raw = libc::pid_t::try_from(pid).ok().filter(|&p| p > 0).ok_or(io::ErrorKind::InvalidInput)?;
        // SAFETY: pidfd_open(2) takes a positive pid and flags and returns a new descriptor or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, raw, 0) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(libc::ESRCH) { Ok(true) } else { Err(err) };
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
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Signal;
    use std::collections::HashMap;
    use std::ffi::{CString, OsStr, OsString};
    use std::fs::{File, Metadata};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// Maximum number of child regular-file `O_EVTONLY` descriptors watched across one `Waiter`.
    const MAX_CHILD_WATCHES: usize = 256;

    /// Events per `kevent(2)` batch and maximum zero-timeout follow-up batches per `wait` call.
    const KEVENT_BATCH: usize = 64;
    const MAX_DRAIN_BATCHES: usize = 16;

    /// Reserved `EVFILT_USER` ident used to wake `poll(kqueue_fd)` when a signal is queued locally (e.g. ESRCH).
    const PENDING_USER_IDENT: libc::uintptr_t = 1;

    /// Vnode flags for watched directories.
    const DIR_VNODE_FLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_LINK
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME
        | libc::NOTE_REVOKE;

    /// Vnode flags for watched direct child regular files.
    const CHILD_VNODE_FLAGS: u32 = libc::NOTE_WRITE
        | libc::NOTE_EXTEND
        | libc::NOTE_ATTRIB
        | libc::NOTE_DELETE
        | libc::NOTE_RENAME
        | libc::NOTE_REVOKE;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct EntrySnap {
        is_file: bool,
        dev: u64,
        ino: u64,
        size: u64,
        mtime_sec: i64,
        mtime_nsec: i64,
        ctime_sec: i64,
        ctime_nsec: i64,
    }

    impl EntrySnap {
        fn from_meta(meta: Metadata) -> Self {
            Self {
                is_file: meta.file_type().is_file(),
                dev: meta.dev(),
                ino: meta.ino(),
                size: meta.size(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            }
        }
    }

    struct DirWatch {
        _file: File,
        path: PathBuf,
        key: (u64, u64),
        entries: HashMap<OsString, EntrySnap>,
        child_ids: HashMap<OsString, usize>,
    }

    struct ChildWatch {
        file: File,
        dir_id: usize,
        name: OsString,
    }

    enum AttachResult {
        Attached(EntrySnap),
        Overflow,
        Skip,
    }

    /// The waiting side. Owned by one thread; `waker` hands others a way to end its wait.
    pub struct Waiter {
        kq: OwnedFd,
        wake_read: File,
        wake_write: Arc<File>,
        next_id: usize,
        dirs: HashMap<usize, DirWatch>,
        watched: HashMap<PathBuf, usize>,
        by_inode: HashMap<(u64, u64), usize>,
        children: HashMap<usize, ChildWatch>,
        exits: HashMap<libc::pid_t, Vec<u64>>,
        pending: Vec<Signal>,
    }

    /// Rings a waiter from another thread: its wait returns with `Signal::Woken`.
    #[derive(Clone)]
    pub struct Waker(Arc<File>);

    impl Waker {
        pub fn wake(&self) -> io::Result<()> {
            loop {
                match (&*self.0).write(&[1u8]) {
                    Ok(_) => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // Pipe buffer is full (ring already pending) or waiter has already dropped.
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::BrokenPipe =>
                    {
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    fn owned_fd(fd: libc::c_int) -> io::Result<OwnedFd> {
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the kernel just returned this descriptor to us and nothing else owns it.
        #[allow(unsafe_code)]
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    #[allow(unsafe_code)]
    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is a live descriptor we own; F_SETFD takes an integer flag.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn set_nonblock(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is a live descriptor we own.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a live descriptor we own; F_SETFL updates its status flags.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn set_nosigpipe(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is a live pipe write descriptor we own; F_SETNOSIGPIPE takes an integer boolean.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETNOSIGPIPE, 1) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn open_kqueue() -> io::Result<OwnedFd> {
        // SAFETY: kqueue(2) takes no arguments and returns a new descriptor or -1.
        let kq = owned_fd(unsafe { libc::kqueue() })?;
        set_cloexec(kq.as_raw_fd())?;
        Ok(kq)
    }

    #[allow(unsafe_code)]
    fn open_wake_pipe() -> io::Result<(File, Arc<File>)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for pipe(2).
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // Own both descriptors immediately so a later fcntl failure closes both cleanly.
        let read_fd = owned_fd(fds[0])?;
        let write_fd = owned_fd(fds[1])?;
        set_cloexec(read_fd.as_raw_fd())?;
        set_cloexec(write_fd.as_raw_fd())?;
        set_nonblock(read_fd.as_raw_fd())?;
        set_nonblock(write_fd.as_raw_fd())?;
        set_nosigpipe(write_fd.as_raw_fd())?;
        Ok((File::from(read_fd), Arc::new(File::from(write_fd))))
    }

    #[allow(unsafe_code)]
    fn open_evtonly(path: &Path, extra_flags: libc::c_int) -> io::Result<File> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let flags = libc::O_EVTONLY | libc::O_CLOEXEC | extra_flags;
        // SAFETY: `c` is a valid NUL-terminated path and `flags` does not include O_CREAT.
        let fd = owned_fd(unsafe { libc::open(c.as_ptr(), flags) })?;
        Ok(File::from(fd))
    }

    fn make_kevent(
        ident: libc::uintptr_t,
        filter: i16,
        flags: u16,
        fflags: u32,
        udata: usize,
    ) -> libc::kevent {
        libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data: 0,
            udata: udata as *mut libc::c_void,
        }
    }

    fn zero_kevent() -> libc::kevent {
        make_kevent(0, 0, 0, 0, 0)
    }

    fn duration_to_timespec(d: Duration) -> libc::timespec {
        const MAX_SECS: u64 = 86_400 * 365;
        if d.as_secs() >= MAX_SECS {
            return libc::timespec {
                tv_sec: MAX_SECS as libc::time_t,
                tv_nsec: 0,
            };
        }
        libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
        }
    }

    #[allow(unsafe_code)]
    fn kevent_register(kq: RawFd, change: &libc::kevent) -> io::Result<()> {
        loop {
            // SAFETY: `kq` is a live kqueue descriptor we own, `change` points to 1 valid kevent,
            // and `nevents == 0` with null eventlist/timeout applies the change without blocking.
            let rc = unsafe {
                libc::kevent(kq, change, 1, std::ptr::null_mut(), 0, std::ptr::null())
            };
            if rc >= 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    #[allow(unsafe_code)]
    fn kevent_wait(
        kq: RawFd,
        events: &mut [libc::kevent],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        let ts = timeout.map(duration_to_timespec);
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        let max = libc::c_int::try_from(events.len()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `kq` is a live kqueue descriptor, `events` is a valid mutable slice of at least
        // `max` kevents, and `ts_ptr` is either null or points to a live `timespec`.
        let n = unsafe {
            libc::kevent(kq, std::ptr::null(), 0, events.as_mut_ptr(), max, ts_ptr)
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    fn push_unique(list: &mut Vec<usize>, id: usize) {
        if !list.contains(&id) {
            list.push(id);
        }
    }

    impl Waiter {
        /// `buffer`: retained for API parity with Linux's inotify read buffer.
        pub fn new(_buffer: usize) -> io::Result<Waiter> {
            let kq = open_kqueue()?;
            let (wake_read, wake_write) = open_wake_pipe()?;
            let wake_ev = make_kevent(
                wake_read.as_raw_fd() as libc::uintptr_t,
                libc::EVFILT_READ,
                libc::EV_ADD,
                0,
                0,
            );
            kevent_register(kq.as_raw_fd(), &wake_ev)?;
            let user_ev = make_kevent(
                PENDING_USER_IDENT,
                libc::EVFILT_USER,
                libc::EV_ADD | libc::EV_CLEAR,
                0,
                0,
            );
            kevent_register(kq.as_raw_fd(), &user_ev)?;
            Ok(Waiter {
                kq,
                wake_read,
                wake_write,
                next_id: 1,
                dirs: HashMap::new(),
                watched: HashMap::new(),
                by_inode: HashMap::new(),
                children: HashMap::new(),
                exits: HashMap::new(),
                pending: Vec::new(),
            })
        }

        pub fn waker(&self) -> Waker {
            Waker(Arc::clone(&self.wake_write))
        }

        fn alloc_id(&mut self) -> usize {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            id
        }

        fn push_pending(&mut self, signal: Signal) {
            self.pending.push(signal);
            let trig = make_kevent(
                PENDING_USER_IDENT,
                libc::EVFILT_USER,
                0,
                libc::NOTE_TRIGGER,
                0,
            );
            let _ = kevent_register(self.kq.as_raw_fd(), &trig);
        }

        /// Watch a directory (once however often it is asked). It must exist.
        pub fn watch_dir(&mut self, dir: &Path) -> io::Result<()> {
            if self.watched.contains_key(dir) {
                return Ok(());
            }
            let file = open_evtonly(dir, libc::O_DIRECTORY)?;
            let meta = file.metadata()?;
            let key = (meta.dev(), meta.ino());
            // Matching Linux inotify: re-watching an inode that moved updates its path without adding a duplicate watch.
            if let Some(&existing_id) = self.by_inode.get(&key) {
                if let Some(dw) = self.dirs.get_mut(&existing_id) {
                    if dw.path != dir {
                        self.watched.remove(&dw.path);
                        dw.path = dir.to_path_buf();
                    }
                    self.watched.insert(dir.to_path_buf(), existing_id);
                }
                return Ok(());
            }
            let dir_id = self.alloc_id();
            let ev = make_kevent(
                file.as_raw_fd() as libc::uintptr_t,
                libc::EVFILT_VNODE,
                libc::EV_ADD | libc::EV_CLEAR,
                DIR_VNODE_FLAGS,
                dir_id,
            );
            kevent_register(self.kq.as_raw_fd(), &ev)?;
            self.dirs.insert(
                dir_id,
                DirWatch {
                    _file: file,
                    path: dir.to_path_buf(),
                    key,
                    entries: HashMap::new(),
                    child_ids: HashMap::new(),
                },
            );
            self.watched.insert(dir.to_path_buf(), dir_id);
            self.by_inode.insert(key, dir_id);
            self.populate_initial(dir_id, dir);
            Ok(())
        }

        fn populate_initial(&mut self, dir_id: usize, dir: &Path) {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            let mut overflowed = false;
            for ent in rd.flatten() {
                let name = ent.file_name();
                let path = dir.join(&name);
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let mut snap = EntrySnap::from_meta(meta);
                if snap.is_file {
                    match self.attach_child(dir_id, &path, &name) {
                        AttachResult::Attached(fstat_snap) => snap = fstat_snap,
                        AttachResult::Overflow => overflowed = true,
                        AttachResult::Skip => {}
                    }
                }
                if let Some(dw) = self.dirs.get_mut(&dir_id) {
                    dw.entries.insert(name, snap);
                }
            }
            if overflowed {
                self.push_pending(Signal::Overflow);
            }
        }

        fn attach_child(&mut self, dir_id: usize, path: &Path, name: &OsStr) -> AttachResult {
            if self.children.len() >= MAX_CHILD_WATCHES {
                return AttachResult::Overflow;
            }
            let file = match open_evtonly(path, libc::O_NOFOLLOW) {
                Ok(f) => f,
                Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    return AttachResult::Overflow;
                }
                Err(_) => return AttachResult::Skip,
            };
            let Ok(meta) = file.metadata() else {
                return AttachResult::Skip;
            };
            if !meta.file_type().is_file() {
                return AttachResult::Skip;
            }
            let cid = self.alloc_id();
            let ev = make_kevent(
                file.as_raw_fd() as libc::uintptr_t,
                libc::EVFILT_VNODE,
                libc::EV_ADD | libc::EV_CLEAR,
                CHILD_VNODE_FLAGS,
                cid,
            );
            if kevent_register(self.kq.as_raw_fd(), &ev).is_err() {
                return AttachResult::Skip;
            }
            // Re-stat after registration so the cached snapshot reflects any write up to the moment the watch armed.
            let snap = file
                .metadata()
                .ok()
                .map(EntrySnap::from_meta)
                .unwrap_or_else(|| EntrySnap::from_meta(meta));
            if let Some(dw) = self.dirs.get_mut(&dir_id) {
                if let Some(old_cid) = dw.child_ids.insert(name.to_os_string(), cid) {
                    self.children.remove(&old_cid);
                }
            }
            self.children.insert(
                cid,
                ChildWatch {
                    file,
                    dir_id,
                    name: name.to_os_string(),
                },
            );
            AttachResult::Attached(snap)
        }

        fn remove_dir_by_id(&mut self, id: usize) -> Option<PathBuf> {
            let dw = self.dirs.remove(&id)?;
            if self.watched.get(&dw.path) == Some(&id) {
                self.watched.remove(&dw.path);
            }
            if self.by_inode.get(&dw.key) == Some(&id) {
                self.by_inode.remove(&dw.key);
            }
            for (_, cid) in dw.child_ids {
                self.children.remove(&cid);
            }
            Some(dw.path)
        }

        /// Stop watching `dir`. A watched directory that moved keeps its watch under its old path; a caller that finds a
        /// different directory at that path drops it here and watches the path again.
        pub fn unwatch_dir(&mut self, dir: &Path) {
            let Some(id) = self.watched.remove(dir) else { return };
            if self.dirs.get(&id).map(|dw| dw.path.as_path()) == Some(dir) {
                self.remove_dir_by_id(id);
            }
        }

        /// Whether `dir` is watched now (a removed directory's watch ends with it).
        pub fn watching(&self, dir: &Path) -> bool {
            self.watched.contains_key(dir)
        }

        /// Directory watches still registered after the events drained so far.
        pub fn watch_count(&self) -> usize {
            self.dirs.len()
        }

        /// Watch a process for its exit, answered once as `Signal::Exited(token)`.
        pub fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
            let raw = libc::pid_t::try_from(pid)
                .ok()
                .filter(|&p| p > 0)
                .ok_or(io::ErrorKind::InvalidInput)?;
            if let Some(tokens) = self.exits.get_mut(&raw) {
                tokens.push(token);
                return Ok(());
            }
            let ev = make_kevent(
                raw as libc::uintptr_t,
                libc::EVFILT_PROC,
                libc::EV_ADD | libc::EV_ONESHOT,
                libc::NOTE_EXIT,
                0,
            );
            match kevent_register(self.kq.as_raw_fd(), &ev) {
                Ok(()) => {
                    self.exits.insert(raw, vec![token]);
                    Ok(())
                }
                // Process already exited (or is already a zombie): emit exit on the next wait, matching pidfd_open.
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                    self.push_pending(Signal::Exited(token));
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }

        /// PSI pressure triggers are Linux-only; returns `ErrorKind::Unsupported` on macOS.
        pub fn watch_pressure(
            &mut self,
            _resource: &str,
            _stall: Duration,
            _window: Duration,
            _token: u64,
        ) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "PSI pressure watch is Linux-only",
            ))
        }

        /// Wait for the next signals, at most `timeout` (None: no bound). A timed-out wait answers none; an
        /// interrupted wait retries within the remaining timeout.
        pub fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Signal>> {
            let mut out = std::mem::take(&mut self.pending);
            let mut events = [zero_kevent(); KEVENT_BATCH];
            let mut dirs_to_rescan = Vec::new();
            let mut woke = false;

            let first_timeout = if out.is_empty() {
                timeout
            } else {
                Some(Duration::ZERO)
            };

            for batch in 0..MAX_DRAIN_BATCHES {
                let batch_timeout = if batch == 0 {
                    first_timeout
                } else {
                    Some(Duration::ZERO)
                };
                let mut n = 0usize;
                let ready = super::poll_readable_with(batch_timeout, |remaining| {
                    n = kevent_wait(self.kq.as_raw_fd(), &mut events, remaining)?;
                    Ok(n > 0)
                })?;
                if !ready {
                    break;
                }
                for ev in &events[..n] {
                    let filter = ev.filter;
                    let flags = ev.flags;
                    let fflags = ev.fflags;
                    let ident = ev.ident;
                    let udata = ev.udata as usize;
                    if flags & libc::EV_ERROR != 0 {
                        continue;
                    }
                    match filter {
                        libc::EVFILT_READ if ident == self.wake_read.as_raw_fd() as libc::uintptr_t => {
                            if self.drain_wake()? {
                                woke = true;
                            }
                        }
                        libc::EVFILT_USER => {}
                        libc::EVFILT_PROC => {
                            let pid = ident as libc::pid_t;
                            if let Some(tokens) = self.exits.remove(&pid) {
                                for token in tokens {
                                    out.push(Signal::Exited(token));
                                }
                            }
                        }
                        libc::EVFILT_VNODE => {
                            self.handle_vnode(udata, fflags, &mut out, &mut dirs_to_rescan);
                        }
                        _ => {}
                    }
                }
                if n < KEVENT_BATCH {
                    break;
                }
            }

            if woke {
                out.push(Signal::Woken);
            }
            for dir_id in dirs_to_rescan {
                self.scan_dir(dir_id, &mut out);
            }
            Ok(out)
        }

        fn drain_wake(&self) -> io::Result<bool> {
            let mut buf = [0u8; 64];
            let mut woke = false;
            loop {
                match (&self.wake_read).read(&mut buf) {
                    Ok(0) => return Ok(woke),
                    Ok(_) => woke = true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(woke),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        fn handle_vnode(
            &mut self,
            id: usize,
            fflags: u32,
            out: &mut Vec<Signal>,
            dirs_to_rescan: &mut Vec<usize>,
        ) {
            if self.dirs.contains_key(&id) {
                if fflags & (libc::NOTE_DELETE | libc::NOTE_REVOKE) != 0 {
                    if let Some(dir) = self.remove_dir_by_id(id) {
                        out.push(Signal::Dir {
                            dir,
                            name: None,
                            settled: true,
                        });
                    }
                    return;
                }
                if fflags & libc::NOTE_RENAME != 0 {
                    if let Some(dw) = self.dirs.get(&id) {
                        out.push(Signal::Dir {
                            dir: dw.path.clone(),
                            name: None,
                            settled: true,
                        });
                    }
                    return;
                }
                if fflags & (libc::NOTE_WRITE | libc::NOTE_LINK) != 0 {
                    push_unique(dirs_to_rescan, id);
                }
                return;
            }

            if fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE) != 0 {
                if let Some(child) = self.children.remove(&id) {
                    if let Some(dw) = self.dirs.get_mut(&child.dir_id) {
                        dw.child_ids.remove(&child.name);
                        if dw.entries.remove(&child.name).is_some() {
                            out.push(Signal::Dir {
                                dir: dw.path.clone(),
                                name: Some(child.name),
                                settled: true,
                            });
                        }
                        push_unique(dirs_to_rescan, child.dir_id);
                    }
                }
                return;
            }

            if fflags & (libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB) != 0 {
                let Some(child) = self.children.get(&id) else {
                    return;
                };
                let dir_id = child.dir_id;
                let name = child.name.clone();
                let updated = child.file.metadata().ok().map(EntrySnap::from_meta);
                if let Some(dw) = self.dirs.get_mut(&dir_id) {
                    if let Some(snap) = updated {
                        dw.entries.insert(name.clone(), snap);
                    }
                    out.push(Signal::Dir {
                        dir: dw.path.clone(),
                        name: Some(name),
                        settled: true,
                    });
                }
            }
        }

        fn scan_dir(&mut self, dir_id: usize, out: &mut Vec<Signal>) {
            let Some((dir_path, key)) = self.dirs.get(&dir_id).map(|dw| (dw.path.clone(), dw.key)) else {
                return;
            };
            // Guard against scanning a replacement directory after our watched directory moved away.
            let same_inode = std::fs::metadata(&dir_path)
                .ok()
                .is_some_and(|m| (m.dev(), m.ino()) == key);
            if !same_inode {
                return;
            }
            let Ok(rd) = std::fs::read_dir(&dir_path) else {
                return;
            };
            let mut current = HashMap::new();
            for ent in rd.flatten() {
                let name = ent.file_name();
                if let Ok(meta) = std::fs::symlink_metadata(dir_path.join(&name)) {
                    current.insert(name, EntrySnap::from_meta(meta));
                }
            }

            let mut to_attach: Vec<(OsString, bool)> = Vec::new();
            let mut dropped_cids: Vec<usize> = Vec::new();
            let can_opportunistic = self.children.len() < MAX_CHILD_WATCHES;

            if let Some(dw) = self.dirs.get_mut(&dir_id) {
                let removed: Vec<OsString> = dw
                    .entries
                    .keys()
                    .filter(|name| !current.contains_key(*name))
                    .cloned()
                    .collect();
                for name in removed {
                    dw.entries.remove(&name);
                    if let Some(cid) = dw.child_ids.remove(&name) {
                        dropped_cids.push(cid);
                    }
                    out.push(Signal::Dir {
                        dir: dir_path.clone(),
                        name: Some(name),
                        settled: true,
                    });
                }

                for (name, snap) in current {
                    match dw.entries.get(&name).copied() {
                        None => {
                            dw.entries.insert(name.clone(), snap);
                            if snap.is_file {
                                to_attach.push((name.clone(), true));
                            }
                            out.push(Signal::Dir {
                                dir: dir_path.clone(),
                                name: Some(name),
                                settled: true,
                            });
                        }
                        Some(prev) if prev != snap => {
                            let inode_changed =
                                prev.is_file != snap.is_file || prev.dev != snap.dev || prev.ino != snap.ino;
                            if inode_changed {
                                if let Some(cid) = dw.child_ids.remove(&name) {
                                    dropped_cids.push(cid);
                                }
                            }
                            dw.entries.insert(name.clone(), snap);
                            if snap.is_file && (inode_changed || !dw.child_ids.contains_key(&name)) {
                                to_attach.push((name.clone(), true));
                            }
                            out.push(Signal::Dir {
                                dir: dir_path.clone(),
                                name: Some(name),
                                settled: true,
                            });
                        }
                        Some(_) => {
                            if snap.is_file && can_opportunistic && !dw.child_ids.contains_key(&name) {
                                to_attach.push((name, false));
                            }
                        }
                    }
                }
            }

            for cid in dropped_cids {
                self.children.remove(&cid);
            }

            let mut overflowed = false;
            for (name, changed) in to_attach {
                match self.attach_child(dir_id, &dir_path.join(&name), &name) {
                    AttachResult::Attached(fstat_snap) => {
                        if let Some(dw) = self.dirs.get_mut(&dir_id) {
                            dw.entries.insert(name, fstat_snap);
                        }
                    }
                    AttachResult::Overflow if changed => overflowed = true,
                    AttachResult::Overflow | AttachResult::Skip => {}
                }
            }
            if overflowed {
                out.push(Signal::Overflow);
            }
        }
    }

    /// The kqueue descriptor: a caller that waits on it beside descriptors of its own (`readable`) drains it with
    /// `wait(Some(Duration::ZERO))`.
    impl AsRawFd for Waiter {
        fn as_raw_fd(&self) -> RawFd {
            self.kq.as_raw_fd()
        }
    }

    /// Block on the kernel's word that `pid` ended, no polling: `kqueue(2)` `EVFILT_PROC` `NOTE_EXIT`. True when it
    /// ended within `timeout`, and true at once when the pid is already gone.
    pub fn wait_gone(pid: u32, timeout: Option<Duration>) -> io::Result<bool> {
        let raw = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let kq = open_kqueue()?;
        let ev = make_kevent(
            raw as libc::uintptr_t,
            libc::EVFILT_PROC,
            libc::EV_ADD | libc::EV_ONESHOT,
            libc::NOTE_EXIT,
            0,
        );
        match kevent_register(kq.as_raw_fd(), &ev) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(true),
            Err(e) => return Err(e),
        }
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
        let mut out = [zero_kevent(); 1];
        loop {
            let remaining = match (timeout, deadline) {
                (None, _) => None,
                (Some(_), Some(end)) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        Some(Duration::ZERO)
                    } else {
                        Some(left)
                    }
                }
                (Some(d), None) => Some(d),
            };
            match kevent_wait(kq.as_raw_fd(), &mut out, remaining) {
                Ok(n) => return Ok(n > 0),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                    if deadline.is_some_and(|end| Instant::now() >= end) {
                        return Ok(false);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use imp::{wait_gone, Waiter, Waker};

fn poll_readable_with<F>(timeout: Option<Duration>, mut poll_once: F) -> io::Result<bool>
where
    F: FnMut(Option<Duration>) -> io::Result<bool>,
{
    let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        let remaining = match (timeout, deadline) {
            (None, _) => None,
            (Some(_), Some(end)) => Some(end.saturating_duration_since(Instant::now())),
            (Some(d), None) => Some(d),
        };
        match poll_once(remaining) {
            Ok(ready) => return Ok(ready),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if deadline.is_some_and(|end| Instant::now() >= end) {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn readable(fds: &[RawFd], timeout: Option<Duration>) -> io::Result<Vec<RawFd>> {
    let mut polls: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let ready = poll_readable_with(timeout, |remaining| {
        for p in &mut polls {
            p.revents = 0;
        }
        // SAFETY: `polls` is a live array of `polls.len()` pollfd records.
        #[allow(unsafe_code)]
        let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout_ms(remaining)) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n > 0)
    })?;
    if !ready {
        return Ok(Vec::new());
    }
    Ok(polls.iter().filter(|p| p.revents != 0).map(|p| p.fd).collect())
}

fn timeout_ms(timeout: Option<Duration>) -> libc::c_int {
    timeout.map_or(-1, |d| {
        d.as_nanos()
            .div_ceil(1_000_000)
            .min(libc::c_int::MAX as u128) as libc::c_int
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::fd::AsRawFd;

    fn scratch() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "fleet-infra-wait-{}",
            hex_encode(&random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir(&p).unwrap();
        p
    }

    #[test]
    fn waiter_and_waker_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Waiter>();
        assert_send_sync::<Waker>();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_inotify_open_does_not_open_the_wake_descriptor() {
        let attempted_wake = std::cell::Cell::new(false);
        let err = Waiter::new_with(
            0,
            || Err(io::Error::from(io::ErrorKind::Unsupported)),
            || {
                attempted_wake.set(true);
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            },
        )
        .err()
        .expect("the first open failed");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(!attempted_wake.get(), "there is no waiter to own a wake descriptor");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_wake_open_closes_the_first_descriptor() {
        use std::fs::File;
        use std::io::Read;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        let (first, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let err = Waiter::new_with(
            0,
            || Ok(File::from(OwnedFd::from(first))),
            || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        )
        .err()
        .expect("the second open failed");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0, "the first descriptor was closed");
    }

    #[test]
    fn a_quiet_watch_times_out_with_nothing_and_a_write_is_named() {
        let dir = scratch();
        let mut w = Waiter::new(4096).unwrap();
        w.watch_dir(&dir).unwrap();
        let began = Instant::now();
        assert!(w.wait(Some(Duration::from_millis(100))).unwrap().is_empty());
        assert!(began.elapsed() >= Duration::from_millis(100));
        std::fs::write(dir.join("f"), b"x").unwrap();
        let got = w.wait(Some(Duration::from_secs(5))).unwrap();
        assert!(got.contains(&Signal::Dir {
            dir: dir.clone(),
            name: Some("f".into()),
            settled: true
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn in_place_append_and_atomic_rename_emit_named_signals() {
        let dir = scratch();
        let room = dir.join("main.jsonl");
        std::fs::write(&room, b"{\"id\":1}\n").unwrap();

        let mut w = Waiter::new(4096).unwrap();
        w.watch_dir(&dir).unwrap();
        assert!(w.wait(Some(Duration::from_millis(20))).unwrap().is_empty());

        // In-place append to a pre-existing file must wake the directory watch with the file name.
        {
            let mut f = OpenOptions::new().append(true).open(&room).unwrap();
            f.write_all(b"{\"id\":2}\n").unwrap();
        }
        let got = w.wait(Some(Duration::from_secs(5))).unwrap();
        assert!(
            got.contains(&Signal::Dir {
                dir: dir.clone(),
                name: Some("main.jsonl".into()),
                settled: true,
            }),
            "expected named signal on in-place append, got {got:?}"
        );

        // Atomic rename over an existing file must emit a named signal and keep tracking appends on the new inode.
        let tmp = dir.join(".main.tmp");
        std::fs::write(&tmp, b"{\"id\":3}\n").unwrap();
        std::fs::rename(&tmp, &room).unwrap();
        let got = w.wait(Some(Duration::from_secs(5))).unwrap();
        assert!(
            got.contains(&Signal::Dir {
                dir: dir.clone(),
                name: Some("main.jsonl".into()),
                settled: true,
            }),
            "expected named signal on atomic rename, got {got:?}"
        );

        let _ = w.wait(Some(Duration::from_millis(20))).unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&room).unwrap();
            f.write_all(b"{\"id\":4}\n").unwrap();
        }
        let got = w.wait(Some(Duration::from_secs(5))).unwrap();
        assert!(
            got.contains(&Signal::Dir {
                dir: dir.clone(),
                name: Some("main.jsonl".into()),
                settled: true,
            }),
            "expected named signal on append after atomic rename, got {got:?}"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn subdirectory_creation_emits_named_signal() {
        let dir = scratch();
        let mut w = Waiter::new(4096).unwrap();
        w.watch_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("dm")).unwrap();
        let got = w.wait(Some(Duration::from_secs(5))).unwrap();
        assert!(
            got.contains(&Signal::Dir {
                dir: dir.clone(),
                name: Some("dm".into()),
                settled: true,
            }),
            "expected named signal on subdir creation, got {got:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waker_after_waiter_drop_is_harmless_and_as_raw_fd_works_with_readable() {
        let dir = scratch();
        let mut w = Waiter::new(4096).unwrap();
        w.watch_dir(&dir).unwrap();
        let waker = w.waker();
        assert!(readable(&[w.as_raw_fd()], Some(Duration::from_millis(20)))
            .unwrap()
            .is_empty());
        std::fs::write(dir.join("x"), b"1").unwrap();
        assert_eq!(
            readable(&[w.as_raw_fd()], Some(Duration::from_secs(5))).unwrap(),
            vec![w.as_raw_fd()]
        );
        let got = w.wait(Some(Duration::ZERO)).unwrap();
        assert!(got.contains(&Signal::Dir {
            dir: dir.clone(),
            name: Some("x".into()),
            settled: true,
        }));
        drop(w);
        assert!(waker.wake().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_moved_watch_counts_until_the_kernel_ignores_it() {
        let root = scratch();
        let dir = root.join("dir");
        let moved = root.join("moved");
        std::fs::create_dir(&dir).unwrap();
        let mut w = Waiter::new(4096).unwrap();
        w.watch_dir(&dir).unwrap();
        std::fs::rename(&dir, &moved).unwrap();
        assert!(w.wait(Some(Duration::ZERO)).unwrap().contains(&Signal::Dir {
            dir: dir.clone(), name: None, settled: true,
        }));
        assert_eq!(w.watch_count(), 1, "moving an inode does not end its watch");
        w.watch_dir(&moved).unwrap();
        assert_eq!(w.watch_count(), 1, "the same inode at its new path still has one watch");
        assert!(!w.watching(&dir));
        std::fs::remove_dir(&moved).unwrap();
        // The kernel can defer IN_IGNORED while another reader holds the removed inode open.
        let deadline = Instant::now() + Duration::from_secs(10);
        let expected = Signal::Dir { dir: moved.clone(), name: None, settled: true };
        let mut saw_retirement = false;
        while w.watching(&moved) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            saw_retirement |= w.wait(Some(left)).unwrap().contains(&expected);
        }
        assert!(saw_retirement, "the kernel settled the removed directory watch");
        assert!(!w.watching(&moved));
        assert_eq!(w.watch_count(), 0, "IN_IGNORED ends the watch");
        std::fs::create_dir(&dir).unwrap();
        w.watch_dir(&dir).unwrap();
        std::fs::write(dir.join("f"), "new").unwrap();
        assert!(w.wait(Some(Duration::ZERO)).unwrap().contains(&Signal::Dir {
            dir: dir.clone(), name: Some("f".into()), settled: true,
        }));
        assert_eq!(w.watch_count(), 1);
        w.unwatch_dir(&dir);
        assert_eq!(w.watch_count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn readable_names_only_the_descriptor_with_a_datagram() {
        let (a, b) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let (c, _d) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let fds = [a.as_raw_fd(), c.as_raw_fd()];
        assert!(readable(&fds, Some(Duration::from_millis(20))).unwrap().is_empty());
        b.send(b"x").unwrap();
        assert_eq!(readable(&fds, None).unwrap(), vec![a.as_raw_fd()]);
    }

    #[test]
    fn readable_retries_eintr_within_timeout() {
        let mut calls = 0usize;
        let ready = poll_readable_with(Some(Duration::from_secs(5)), |_| {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(true)
            }
        })
        .expect("poll_readable_with must retry EINTR");
        assert!(ready, "readable must retry EINTR within remaining timeout");
        assert_eq!(calls, 2);

        let mut expired_calls = 0usize;
        let expired = poll_readable_with(Some(Duration::ZERO), |_| {
            expired_calls += 1;
            Err(io::Error::from(io::ErrorKind::Interrupted))
        })
        .expect("expired poll must return Ok(false)");
        assert!(!expired);
        assert_eq!(expired_calls, 1);
    }

    #[test]
    fn a_waker_ends_an_unbounded_wait_and_an_exit_is_seen() {
        let mut w = Waiter::new(0).unwrap();
        let waker = w.waker();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            waker.wake().unwrap();
        });
        assert_eq!(w.wait(None).unwrap(), vec![Signal::Woken]);
        t.join().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        w.watch_exit(child.id(), 7).unwrap();
        assert_eq!(
            w.wait(Some(Duration::from_secs(5))).unwrap(),
            vec![Signal::Exited(7)]
        );
        child.wait().unwrap();
        assert!(
            w.wait(Some(Duration::from_millis(10))).unwrap().is_empty(),
            "an exit is said once"
        );
    }

    #[test]
    fn watch_exit_rejects_invalid_pid_and_wait_gone_tracks_exit_and_timeout() {
        let mut real = Waiter::new(0).unwrap();
        assert_eq!(
            real.watch_exit(0, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            real.watch_exit(u32::MAX, 2).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            wait_gone(0, Some(Duration::from_millis(10))).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let mut sleeper = std::process::Command::new("sleep").arg("10").spawn().unwrap();
        assert!(!wait_gone(sleeper.id(), Some(Duration::from_millis(30))).unwrap());
        let _ = sleeper.kill();
        assert!(wait_gone(sleeper.id(), Some(Duration::from_secs(5))).unwrap());
        let _ = sleeper.wait();
        assert!(wait_gone(sleeper.id(), Some(Duration::from_millis(30))).unwrap());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn watch_pressure_is_unsupported_on_macos() {
        let mut w = Waiter::new(0).unwrap();
        let err = w
            .watch_pressure("cpu", Duration::from_millis(50), Duration::from_secs(1), 1)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod hardening_w3_tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn drain_inotify_stops_on_eof_without_spinning_and_watch_exit_rejects_invalid_pid() {
        let (inotify_end, peer) = UnixStream::pair().unwrap();
        inotify_end.set_nonblocking(true).unwrap();
        drop(peer);
        let (wake_end, _wake_peer) = UnixStream::pair().unwrap();
        wake_end.set_nonblocking(true).unwrap();
        let mut waiter = Waiter::new_with(
            0,
            || Ok(File::from(OwnedFd::from(inotify_end))),
            || Ok(File::from(OwnedFd::from(wake_end))),
        )
        .unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = tx.send(waiter.wait(Some(Duration::from_millis(50))).map_err(|e| e.kind()));
        });
        let got = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drain_inotify must not spin on EOF");
        let _ = handle.join();
        assert_eq!(got, Ok(Vec::new()));

        let mut real = Waiter::new(0).unwrap();
        assert_eq!(
            real.watch_exit(0, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            real.watch_exit(u32::MAX, 2).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
