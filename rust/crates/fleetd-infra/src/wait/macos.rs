//! The macOS `Waiter`: kqueue(2) with `O_EVTONLY` vnode watches, `EVFILT_PROC` for process exit,
//! and a self-pipe another thread rings — the `imp` module wait.rs re-exports on macOS.

use super::{
    child_watch_fd_budget, note_budget_exhausted, watch_fd_budget, watch_fd_used,
    ChildWatchPermit, EntrySnap, PolledDir, Signal, TimePollCore, WatchFdPermit,
    CHILD_WATCH_FDS_USED, FALLBACK_POLL_INTERVAL,
};
use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

struct DirWatch {
    _permit: WatchFdPermit,
    _file: File,
    path: PathBuf,
    key: (u64, u64),
    entries: HashMap<OsString, EntrySnap>,
    child_ids: HashMap<OsString, usize>,
    /// True when one or more regular files in this directory did not fit in the process-wide watch FD budget
    /// and therefore rely on periodic metadata checks (time-based fallback) for in-place appends.
    has_unwatched_files: bool,
}

struct ChildWatch {
    _permit: ChildWatchPermit,
    file: File,
    dir_id: usize,
    name: OsString,
}

enum AttachResult {
    Attached(EntrySnap),
    BudgetFull,
    Skip,
}

struct KqueueWaiter {
    _permit: WatchFdPermit,
    kq: OwnedFd,
    wake_read: File,
    wake_write: Arc<File>,
    next_id: usize,
    dirs: HashMap<usize, DirWatch>,
    watched: HashMap<PathBuf, usize>,
    by_inode: HashMap<(u64, u64), usize>,
    children: HashMap<usize, ChildWatch>,
    polled_dirs: HashMap<PathBuf, PolledDir>,
    exits: HashMap<libc::pid_t, Vec<u64>>,
    pending: Vec<Signal>,
    next_poll: Instant,
}

enum Inner {
    Kqueue(KqueueWaiter),
    TimePoll(TimePollCore),
}

/// The waiting side. Owned by one thread; `waker` hands others a way to end its wait.
pub struct Waiter(Inner);

#[derive(Clone)]
enum WakeInner {
    Pipe(Arc<File>),
    Condvar(Arc<(Mutex<bool>, Condvar)>),
}

/// Rings a waiter from another thread: its wait returns with `Signal::Woken`.
#[derive(Clone)]
pub struct Waker(WakeInner);

impl Waker {
    pub fn wake(&self) -> io::Result<()> {
        match &self.0 {
            WakeInner::Pipe(pipe) => loop {
                match (&**pipe).write(&[1u8]) {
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
    let ts_ptr = ts
        .as_ref()
        .map_or(std::ptr::null(), |t| t as *const libc::timespec);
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
        let Some(permit) = WatchFdPermit::try_acquire(3) else {
            return Ok(Waiter(Inner::TimePoll(TimePollCore::new())));
        };
        match KqueueWaiter::new(permit) {
            Ok(kq) => Ok(Waiter(Inner::Kqueue(kq))),
            Err(e) if crate::nofile::is_fd_exhausted(&e) => {
                note_budget_exhausted(watch_fd_used(), watch_fd_budget());
                Ok(Waiter(Inner::TimePoll(TimePollCore::new())))
            }
            Err(e) => Err(e),
        }
    }

    pub fn waker(&self) -> Waker {
        match &self.0 {
            Inner::Kqueue(k) => Waker(WakeInner::Pipe(Arc::clone(&k.wake_write))),
            Inner::TimePoll(t) => Waker(WakeInner::Condvar(Arc::clone(&t.wake))),
        }
    }

    /// Watch a directory (once however often it is asked). It must exist.
    pub fn watch_dir(&mut self, dir: &Path) -> io::Result<()> {
        match &mut self.0 {
            Inner::Kqueue(k) => k.watch_dir(dir),
            Inner::TimePoll(t) => t.watch_dir(dir),
        }
    }

    /// `watch_dir` of a name the caller holds too.
    pub fn watch_shared(&mut self, dir: &Arc<Path>) -> io::Result<()> {
        self.watch_dir(dir)
    }

    /// Stop watching `dir`. A watched directory that moved keeps its watch under its old path; a caller that finds a
    /// different directory at that path drops it here and watches the path again.
    pub fn unwatch_dir(&mut self, dir: &Path) {
        match &mut self.0 {
            Inner::Kqueue(k) => k.unwatch_dir(dir),
            Inner::TimePoll(t) => t.unwatch_dir(dir),
        }
    }

    /// Whether `dir` is watched now (a removed directory's watch ends with it).
    pub fn watching(&self, dir: &Path) -> bool {
        match &self.0 {
            Inner::Kqueue(k) => k.watching(dir),
            Inner::TimePoll(t) => t.watching(dir),
        }
    }

    /// Directory watches still registered after the events drained so far.
    pub fn watch_count(&self) -> usize {
        match &self.0 {
            Inner::Kqueue(k) => k.watch_count(),
            Inner::TimePoll(t) => t.watch_count(),
        }
    }

    /// Watch a process for its exit, answered once as `Signal::Exited(token)`.
    pub fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
        match &mut self.0 {
            Inner::Kqueue(k) => k.watch_exit(pid, token),
            Inner::TimePoll(t) => t.watch_exit(pid, token),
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
        match &mut self.0 {
            Inner::Kqueue(k) => k.wait(timeout),
            Inner::TimePoll(t) => t.wait(timeout),
        }
    }
}

impl KqueueWaiter {
    fn new(permit: WatchFdPermit) -> io::Result<Self> {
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
        Ok(Self {
            _permit: permit,
            kq,
            wake_read,
            wake_write,
            next_id: 1,
            dirs: HashMap::new(),
            watched: HashMap::new(),
            by_inode: HashMap::new(),
            children: HashMap::new(),
            polled_dirs: HashMap::new(),
            exits: HashMap::new(),
            pending: Vec::new(),
            next_poll: Instant::now() + FALLBACK_POLL_INTERVAL,
        })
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

    fn watch_dir(&mut self, dir: &Path) -> io::Result<()> {
        if self.watched.contains_key(dir) || self.polled_dirs.contains_key(dir) {
            return Ok(());
        }
        let Some(dir_permit) = WatchFdPermit::try_acquire(1) else {
            let pd = PolledDir::open(dir)?;
            self.polled_dirs.insert(dir.to_path_buf(), pd);
            self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
            return Ok(());
        };
        let file = match open_evtonly(dir, libc::O_DIRECTORY) {
            Ok(f) => f,
            Err(e) if crate::nofile::is_fd_exhausted(&e) => {
                drop(dir_permit);
                note_budget_exhausted(watch_fd_used(), watch_fd_budget());
                let pd = PolledDir::open(dir)?;
                self.polled_dirs.insert(dir.to_path_buf(), pd);
                self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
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
                _permit: dir_permit,
                _file: file,
                path: dir.to_path_buf(),
                key,
                entries: HashMap::new(),
                child_ids: HashMap::new(),
                has_unwatched_files: false,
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
        let mut unwatched = false;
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
                    AttachResult::BudgetFull => unwatched = true,
                    AttachResult::Skip => {}
                }
            }
            if let Some(dw) = self.dirs.get_mut(&dir_id) {
                dw.entries.insert(name, snap);
            }
        }
        if unwatched {
            if let Some(dw) = self.dirs.get_mut(&dir_id) {
                dw.has_unwatched_files = true;
            }
            self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
        }
    }

    fn attach_child(&mut self, dir_id: usize, path: &Path, name: &OsStr) -> AttachResult {
        let Some(child_permit) = ChildWatchPermit::try_acquire() else {
            return AttachResult::BudgetFull;
        };
        let file = match open_evtonly(path, libc::O_NOFOLLOW) {
            Ok(f) => f,
            Err(e) if crate::nofile::is_fd_exhausted(&e) => {
                drop(child_permit);
                note_budget_exhausted(watch_fd_used(), watch_fd_budget());
                return AttachResult::BudgetFull;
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
                _permit: child_permit,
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

    fn unwatch_dir(&mut self, dir: &Path) {
        self.polled_dirs.remove(dir);
        let Some(id) = self.watched.remove(dir) else { return };
        if self.dirs.get(&id).map(|dw| dw.path.as_path()) == Some(dir) {
            self.remove_dir_by_id(id);
        }
    }

    fn watching(&self, dir: &Path) -> bool {
        self.watched.contains_key(dir) || self.polled_dirs.contains_key(dir)
    }

    fn watch_count(&self) -> usize {
        self.dirs.len() + self.polled_dirs.len()
    }

    fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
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

    fn needs_time_poll(&self) -> bool {
        !self.polled_dirs.is_empty() || self.dirs.values().any(|d| d.has_unwatched_files)
    }

    fn poll_fallback_dirs(&mut self, out: &mut Vec<Signal>) {
        let mut gone = Vec::new();
        for (path, pd) in &mut self.polled_dirs {
            if !pd.scan(out) {
                gone.push(path.clone());
            }
        }
        for path in gone {
            self.polled_dirs.remove(&path);
        }
        let dir_ids: Vec<usize> = self
            .dirs
            .iter()
            .filter(|(_, dw)| dw.has_unwatched_files)
            .map(|(&id, _)| id)
            .collect();
        for dir_id in dir_ids {
            self.scan_dir(dir_id, out);
        }
        self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
    }

    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Signal>> {
        let mut out = std::mem::take(&mut self.pending);
        let mut events = [zero_kevent(); KEVENT_BATCH];
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));

        loop {
            let mut dirs_to_rescan = Vec::new();
            let mut woke = false;
            let polling = self.needs_time_poll();

            let first_timeout = if !out.is_empty() {
                Some(Duration::ZERO)
            } else {
                let until_deadline = match (timeout, deadline) {
                    (None, _) => None,
                    (Some(_), Some(end)) => Some(end.saturating_duration_since(Instant::now())),
                    (Some(d), None) => Some(d),
                };
                if polling {
                    let until_poll = self.next_poll.saturating_duration_since(Instant::now());
                    Some(until_deadline.map_or(until_poll, |d| d.min(until_poll)))
                } else {
                    until_deadline
                }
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
                        libc::EVFILT_READ
                            if ident == self.wake_read.as_raw_fd() as libc::uintptr_t =>
                        {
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
            if polling && Instant::now() >= self.next_poll {
                self.poll_fallback_dirs(&mut out);
            }
            if !out.is_empty() || !polling || timeout == Some(Duration::ZERO) {
                return Ok(out);
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok(out);
            }
        }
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
        let Some((dir_path, key)) = self.dirs.get(&dir_id).map(|dw| (dw.path.clone(), dw.key))
        else {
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

        let mut to_attach: Vec<OsString> = Vec::new();
        let mut dropped_cids: Vec<usize> = Vec::new();
        let can_opportunistic =
            CHILD_WATCH_FDS_USED.load(Ordering::Relaxed) < child_watch_fd_budget();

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
                            to_attach.push(name.clone());
                        }
                        out.push(Signal::Dir {
                            dir: dir_path.clone(),
                            name: Some(name),
                            settled: true,
                        });
                    }
                    Some(prev) if prev != snap => {
                        let inode_changed = prev.is_file != snap.is_file
                            || prev.dev != snap.dev
                            || prev.ino != snap.ino;
                        if inode_changed {
                            if let Some(cid) = dw.child_ids.remove(&name) {
                                dropped_cids.push(cid);
                            }
                        }
                        dw.entries.insert(name.clone(), snap);
                        if snap.is_file && (inode_changed || !dw.child_ids.contains_key(&name))
                        {
                            to_attach.push(name.clone());
                        }
                        out.push(Signal::Dir {
                            dir: dir_path.clone(),
                            name: Some(name),
                            settled: true,
                        });
                    }
                    Some(_) => {
                        if snap.is_file
                            && can_opportunistic
                            && !dw.child_ids.contains_key(&name)
                        {
                            to_attach.push(name);
                        }
                    }
                }
            }
        }

        for cid in dropped_cids {
            self.children.remove(&cid);
        }

        for name in to_attach {
            match self.attach_child(dir_id, &dir_path.join(&name), &name) {
                AttachResult::Attached(fstat_snap) => {
                    if let Some(dw) = self.dirs.get_mut(&dir_id) {
                        dw.entries.insert(name, fstat_snap);
                    }
                }
                AttachResult::BudgetFull | AttachResult::Skip => {}
            }
        }

        if let Some(dw) = self.dirs.get_mut(&dir_id) {
            dw.has_unwatched_files = dw
                .entries
                .iter()
                .any(|(name, snap)| snap.is_file && !dw.child_ids.contains_key(name));
        }
    }
}

/// The kqueue descriptor (or `-1` when in 0-FD time-polling fallback, which `poll(2)` safely ignores): a caller
/// that waits on it beside descriptors of its own (`readable`) drains it with `wait(Some(Duration::ZERO))`.
impl AsRawFd for Waiter {
    fn as_raw_fd(&self) -> RawFd {
        match &self.0 {
            Inner::Kqueue(k) => k.kq.as_raw_fd(),
            Inner::TimePoll(_) => -1,
        }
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
