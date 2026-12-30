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
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::{wait_gone, Waiter, Waker};
#[cfg(target_os = "macos")]
pub use macos::{wait_gone, Waiter, Waker};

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
        // The end of the stream is waited for, as `until_settled` says why: a child another test forks holds a copy of the
        // first descriptor until its exec. A kept descriptor hangs.
        peer.set_read_timeout(Some(crate::testwait::HANG)).unwrap();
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
}
