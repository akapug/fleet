//! Waiting on the kernel's change signals, with no wakeup at rest: on Linux, inotify for directories (and the files in
//! them), a pidfd for a process's exit, a PSI trigger for pressure, and an eventfd another thread rings; on macOS,
//! kqueue(2) with O_EVTONLY vnode watches (directory plus process-budgeted child regular files for in-place appends),
//! EVFILT_PROC for process exit, and a self-pipe another thread rings. One blocking wait covers them all, with the
//! caller's timeout; `None` waits until something happens. What a signal means is the caller's.
//!
//! All `Waiter`s in the process share one descriptor budget sized to a quarter of the current soft `RLIMIT_NOFILE`
//! (capped at `MAX_PROCESS_WATCH_FDS`), so socket `accept()` loops always keep descriptor headroom. When the process-wide
//! watch budget is exhausted (or the kernel answers `EMFILE`/`ENFILE`), `Waiter` logs once and falls back to bounded
//! time-based polling (0 extra descriptors) instead of starving `accept()`.
//!
//! A file is watched through its directory, so a file that does not exist yet, or is replaced by a rename (every atomic
//! write), is still seen; the caller matches the entry name.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Upper bound on process-wide watch descriptors even when `RLIMIT_NOFILE` is huge.
const MAX_PROCESS_WATCH_FDS: usize = 1024;

/// Polling cadence used when the process-wide watch FD budget is exhausted and a watch falls back to looking by time.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Total descriptors currently held by all `Waiter`s across this process (kqueue/inotify, wake fds, dir/child vnode
/// fds, pidfds, and PSI trigger fds).
static WATCH_FDS_USED: AtomicUsize = AtomicUsize::new(0);

/// Subset of `WATCH_FDS_USED` held by macOS per-file child vnode watches, capped at half the watch budget so child
/// files in one large directory never starve `Waiter` creation or directory watches.
#[cfg(target_os = "macos")]
static CHILD_WATCH_FDS_USED: AtomicUsize = AtomicUsize::new(0);

/// Once-per-episode latch so hitting the watch FD budget logs clearly without flooding stderr.
static BUDGET_LOGGED: AtomicBool = AtomicBool::new(false);

/// Descriptors currently held by all `Waiter`s in this process.
pub fn watch_fd_used() -> usize {
    WATCH_FDS_USED.load(Ordering::Acquire)
}

/// Process-wide watch descriptor budget: one quarter of the current soft `RLIMIT_NOFILE` limit, capped at
/// `MAX_PROCESS_WATCH_FDS`, so `accept()` and active connections always retain at least 75% of the limit.
pub fn watch_fd_budget() -> usize {
    let soft = match crate::nofile::current() {
        Ok(lim) if !crate::nofile::is_infinity(lim.soft) => {
            usize::try_from(lim.soft).unwrap_or(usize::MAX)
        }
        _ => 65_536,
    };
    (soft / 4).min(MAX_PROCESS_WATCH_FDS)
}

/// Share of [`watch_fd_budget`] available for macOS per-file child vnode watches (at most half the watch budget).
#[cfg(target_os = "macos")]
pub fn child_watch_fd_budget() -> usize {
    watch_fd_budget() / 2
}

fn note_budget_exhausted(used: usize, budget: usize) {
    if BUDGET_LOGGED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        let limits = match crate::nofile::current() {
            Ok(l) => format!(
                "soft={} hard={}",
                crate::nofile::format_limit(l.soft),
                crate::nofile::format_limit(l.hard)
            ),
            Err(_) => "soft=unknown hard=unknown".to_owned(),
        };
        eprintln!(
            "fleetd-infra: watch fd budget reached ({used}/{budget}, RLIMIT_NOFILE {limits}); falling back to time-based polling ({}ms) so accept() keeps descriptor headroom",
            FALLBACK_POLL_INTERVAL.as_millis()
        );
    }
}

/// RAII reservation of `count` descriptors against the process-wide watch budget.
struct WatchFdPermit(usize);

impl WatchFdPermit {
    fn try_acquire(count: usize) -> Option<Self> {
        if count == 0 {
            return Some(Self(0));
        }
        let budget = watch_fd_budget();
        let mut cur = WATCH_FDS_USED.load(Ordering::Relaxed);
        loop {
            if cur.saturating_add(count) > budget {
                note_budget_exhausted(cur, budget);
                return None;
            }
            match WATCH_FDS_USED.compare_exchange_weak(
                cur,
                cur + count,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(count)),
                Err(actual) => cur = actual,
            }
        }
    }

    #[cfg(test)]
    fn zero() -> Self {
        Self(0)
    }
}

impl Drop for WatchFdPermit {
    fn drop(&mut self) {
        if self.0 > 0 {
            let prev = WATCH_FDS_USED.fetch_sub(self.0, Ordering::AcqRel);
            let after = prev.saturating_sub(self.0);
            let budget = watch_fd_budget();
            if after < budget.saturating_sub((budget / 8).max(1)) {
                BUDGET_LOGGED.store(false, Ordering::Relaxed);
            }
        }
    }
}

/// RAII reservation of one macOS child-file `O_EVTONLY` descriptor against both the child sub-budget and the
/// process-wide watch budget.
#[cfg(target_os = "macos")]
struct ChildWatchPermit {
    _total: WatchFdPermit,
}

#[cfg(target_os = "macos")]
impl ChildWatchPermit {
    fn try_acquire() -> Option<Self> {
        let child_cap = child_watch_fd_budget();
        let mut cur = CHILD_WATCH_FDS_USED.load(Ordering::Relaxed);
        loop {
            if cur >= child_cap {
                note_budget_exhausted(watch_fd_used(), watch_fd_budget());
                return None;
            }
            match CHILD_WATCH_FDS_USED.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
        let Some(total) = WatchFdPermit::try_acquire(1) else {
            CHILD_WATCH_FDS_USED.fetch_sub(1, Ordering::AcqRel);
            return None;
        };
        Some(Self { _total: total })
    }
}

#[cfg(target_os = "macos")]
impl Drop for ChildWatchPermit {
    fn drop(&mut self) {
        CHILD_WATCH_FDS_USED.fetch_sub(1, Ordering::AcqRel);
    }
}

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

/// Left as its own stamp on purpose: `is_file` distinguishes a file entry from a directory entry in
/// the polled-dir watch, which the canonical `FileStamp` (a present-file stat) does not carry.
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
/// own-stamp: holds is_file beside the identity, and mtime as seconds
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

/// One directory watched by time-based metadata snapshots (0 held file descriptors).
struct PolledDir {
    path: PathBuf,
    key: (u64, u64),
    entries: HashMap<OsString, EntrySnap>,
}

impl PolledDir {
    fn open(dir: &Path) -> io::Result<Self> {
        let meta = std::fs::metadata(dir)?;
        if !meta.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        let key = (meta.dev(), meta.ino());
        let mut entries = HashMap::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let name = ent.file_name();
                if let Ok(m) = std::fs::symlink_metadata(dir.join(&name)) {
                    entries.insert(name, EntrySnap::from_meta(m));
                }
            }
        }
        Ok(Self {
            path: dir.to_path_buf(),
            key,
            entries,
        })
    }

    /// Diff the directory against its last snapshot. Returns `false` if the directory disappeared or its inode changed.
    fn scan(&mut self, out: &mut Vec<Signal>) -> bool {
        let same_dir = std::fs::metadata(&self.path)
            .ok()
            .is_some_and(|m| m.is_dir() && (m.dev(), m.ino()) == self.key);
        if !same_dir {
            out.push(Signal::Dir {
                dir: self.path.clone(),
                name: None,
                settled: true,
            });
            return false;
        }
        let Ok(rd) = std::fs::read_dir(&self.path) else {
            return true;
        };
        let mut current = HashMap::new();
        for ent in rd.flatten() {
            let name = ent.file_name();
            if let Ok(m) = std::fs::symlink_metadata(self.path.join(&name)) {
                current.insert(name, EntrySnap::from_meta(m));
            }
        }
        for old_name in self.entries.keys() {
            if !current.contains_key(old_name) {
                out.push(Signal::Dir {
                    dir: self.path.clone(),
                    name: Some(old_name.clone()),
                    settled: true,
                });
            }
        }
        for (name, snap) in &current {
            if self.entries.get(name) != Some(snap) {
                out.push(Signal::Dir {
                    dir: self.path.clone(),
                    name: Some(name.clone()),
                    settled: true,
                });
            }
        }
        self.entries = current;
        true
    }
}

/// Whether `pid` has exited (or become an unreaped zombie on Linux). Uses zero persistent descriptors.
#[allow(unsafe_code)]
fn pid_exited(pid: libc::pid_t) -> bool {
    // SAFETY: kill(pid, 0) sends no signal and only checks process existence.
    if unsafe { libc::kill(pid, 0) } < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(after) = stat.rsplit_once(") ").map(|(_, rest)| rest) {
                if matches!(after.as_bytes().first(), Some(b'Z' | b'X' | b'x')) {
                    return true;
                }
            }
        }
    }
    false
}

/// Zero-FD time-polling fallback backend shared by both Linux and macOS when the process-wide watch budget is full.
struct TimePollCore {
    wake: Arc<(Mutex<bool>, Condvar)>,
    dirs: HashMap<PathBuf, PolledDir>,
    exits: HashMap<libc::pid_t, Vec<u64>>,
    pending: Vec<Signal>,
    next_poll: Instant,
}

impl TimePollCore {
    fn new() -> Self {
        Self {
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            dirs: HashMap::new(),
            exits: HashMap::new(),
            pending: Vec::new(),
            next_poll: Instant::now() + FALLBACK_POLL_INTERVAL,
        }
    }

    fn watch_dir(&mut self, dir: &Path) -> io::Result<()> {
        if self.dirs.contains_key(dir) {
            return Ok(());
        }
        let pd = PolledDir::open(dir)?;
        self.dirs.insert(dir.to_path_buf(), pd);
        self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
        Ok(())
    }

    fn unwatch_dir(&mut self, dir: &Path) {
        self.dirs.remove(dir);
    }

    fn watching(&self, dir: &Path) -> bool {
        self.dirs.contains_key(dir)
    }

    fn watch_count(&self) -> usize {
        self.dirs.len()
    }

    fn watch_exit(&mut self, pid: u32, token: u64) -> io::Result<()> {
        let raw = libc::pid_t::try_from(pid)
            .ok()
            .filter(|&p| p > 0)
            .ok_or(io::ErrorKind::InvalidInput)?;
        if pid_exited(raw) {
            self.pending.push(Signal::Exited(token));
            return Ok(());
        }
        self.exits.entry(raw).or_default().push(token);
        Ok(())
    }

    fn poll_once(&mut self, out: &mut Vec<Signal>) {
        let mut gone_dirs = Vec::new();
        for (path, pd) in &mut self.dirs {
            if !pd.scan(out) {
                gone_dirs.push(path.clone());
            }
        }
        for path in gone_dirs {
            self.dirs.remove(&path);
        }
        let mut gone_pids = Vec::new();
        for (&pid, tokens) in &self.exits {
            if pid_exited(pid) {
                for &tok in tokens {
                    out.push(Signal::Exited(tok));
                }
                gone_pids.push(pid);
            }
        }
        for pid in gone_pids {
            self.exits.remove(&pid);
        }
        self.next_poll = Instant::now() + FALLBACK_POLL_INTERVAL;
    }

    fn take_woken(&self) -> bool {
        let mut guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        let was = *guard;
        *guard = false;
        was
    }

    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Signal>> {
        let mut out = std::mem::take(&mut self.pending);
        if self.take_woken() {
            out.push(Signal::Woken);
        }
        if !out.is_empty() {
            return Ok(out);
        }
        if timeout == Some(Duration::ZERO) {
            if Instant::now() >= self.next_poll && (!self.dirs.is_empty() || !self.exits.is_empty()) {
                self.poll_once(&mut out);
            }
            return Ok(out);
        }
        let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
        loop {
            let now = Instant::now();
            let has_targets = !self.dirs.is_empty() || !self.exits.is_empty();
            if has_targets && now >= self.next_poll {
                self.poll_once(&mut out);
                if !out.is_empty() {
                    return Ok(out);
                }
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok(out);
            }
            let now = Instant::now();
            let until_poll = has_targets.then(|| self.next_poll.saturating_duration_since(now));
            let until_deadline = deadline.map(|end| end.saturating_duration_since(now));
            let step = match (until_poll, until_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let guard = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                drop(guard);
                if self.take_woken() {
                    out.push(Signal::Woken);
                }
                return Ok(out);
            }
            match step {
                Some(d) => {
                    let (mut g, _) = self
                        .wake
                        .1
                        .wait_timeout(guard, d)
                        .unwrap_or_else(|e| e.into_inner());
                    if *g {
                        *g = false;
                        out.push(Signal::Woken);
                        return Ok(out);
                    }
                }
                None => {
                    let mut g = self.wake.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                    if *g {
                        *g = false;
                        out.push(Signal::Woken);
                        return Ok(out);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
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
}

#[cfg(target_os = "macos")]
mod imp {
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
    let asked: Vec<_> = fds.iter().map(|&fd| Some((fd, false))).collect();
    let ready = ready(&asked, timeout)?;
    Ok(fds
        .iter()
        .zip(ready)
        .filter(|(_, r)| *r)
        .map(|(fd, _)| *fd)
        .collect())
}

/// Which of `asked` can be read, or written where its flag says so, (or are closed, or in error) within `timeout`, in
/// the asked order. A None is not looked at: a closed peer would end each wait at once for a caller with no use for it.
pub fn ready(asked: &[Option<(RawFd, bool)>], timeout: Option<Duration>) -> io::Result<Vec<bool>> {
    let mut polls: Vec<libc::pollfd> = asked
        .iter()
        .map(|a| libc::pollfd {
            fd: a.map_or(-1, |(fd, _)| fd),
            events: if a.is_some_and(|(_, write)| write) {
                libc::POLLOUT
            } else {
                libc::POLLIN
            },
            revents: 0,
        })
        .collect();
    let any = poll_readable_with(timeout, |remaining| {
        for p in &mut polls {
            p.revents = 0;
        }
        // SAFETY: `polls` is a live array of `polls.len()` pollfd records.
        #[allow(unsafe_code)]
        let n = unsafe {
            libc::poll(
                polls.as_mut_ptr(),
                polls.len() as libc::nfds_t,
                timeout_ms(remaining),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n > 0)
    })?;
    Ok(polls.iter().map(|p| any && p.revents != 0).collect())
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

    fn scratch() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "fleet-infra-wait-{}",
            hex_encode(&random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir(&p).unwrap();
        p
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

    /// Every signal until `name` settles, or a hang ends it. A writer's close is its last holder's: a child another
    /// test forks between the open and its exec holds the file open too, so a first wait can end on the write alone.
    fn until_settled(w: &mut Waiter, name: &str) -> Vec<Signal> {
        let deadline = std::time::Instant::now() + crate::testwait::HANG;
        let mut got = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            got.extend(w.wait(Some(left)).unwrap());
            let settled = got.iter().any(|s| {
                matches!(s, Signal::Dir { name: Some(n), settled: true, .. } if n == name)
            });
            if settled || left.is_zero() {
                return got;
            }
        }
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
        let got = until_settled(&mut w, "main.jsonl");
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
        let got = until_settled(&mut w, "main.jsonl");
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
        let got = until_settled(&mut w, "main.jsonl");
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
            let _ = tx.send(
                waiter
                    .wait(Some(Duration::from_millis(50)))
                    .map_err(|e| e.kind()),
            );
        });
        let got = rx
            // The event is the answer arriving; `crate::testwait::patience` is that one limit, never a guess at 2 s.
            .recv_timeout(crate::testwait::patience())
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

    #[test]
    fn a_waiter_built_on_a_zero_limit_is_ready_to_watch() {
        let mut w = Waiter::new(0).expect("a zero limit is a valid watcher");
        let _ = w.wait(Some(Duration::from_millis(1)));
    }
}
