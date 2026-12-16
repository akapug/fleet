//! Waiting on the kernel's change signals, with no wakeup at rest: inotify for directories (and the files in them), a
//! pidfd for a process's exit, a PSI trigger for pressure, and an eventfd another thread rings. One poll(2) covers them
//! all, with the caller's timeout; `None` waits until something happens. What a signal means is the caller's.
//!
//! A file is watched through its directory, so a file that does not exist yet, or is replaced by a rename (every atomic
//! write), is still seen; the caller matches the entry name.

use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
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

    fn new_with(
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

    /// Wait for the next signals, at most `timeout` (None: no bound). An interrupted or timed-out wait answers none.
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
        let ms = timeout_ms(timeout);
        // SAFETY: `fds` is a live array of `fds.len()` pollfd records.
        #[allow(unsafe_code)]
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(Vec::new())
            } else {
                Err(e)
            };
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

/// Block on the kernel's word that `pid` ended, no polling: `pidfd_open(2)` + `poll(2)` (gen3 `fleetd/seats/procs.py`
/// `wait_gone`). True when it ended within `timeout`, and true at once when the pid is already gone; Err for an
/// unreadable pidfd (or a kernel without `pidfd_open`).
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

/// Which of `fds` are readable (or closed, or in error) within `timeout` (None: no bound), in one poll(2): gen3
/// fleetd/fdwait.py `readable`. An interrupted or timed-out wait answers none. The descriptors stay the caller's.
pub fn readable(fds: &[RawFd], timeout: Option<Duration>) -> io::Result<Vec<RawFd>> {
    let mut polls: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    // SAFETY: `polls` is a live array of `polls.len()` pollfd records.
    #[allow(unsafe_code)]
    let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout_ms(timeout)) };
    if n < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted { Ok(Vec::new()) } else { Err(e) };
    }
    Ok(polls.iter().filter(|p| p.revents != 0).map(|p| p.fd).collect())
}

fn timeout_ms(timeout: Option<Duration>) -> libc::c_int {
    timeout.map_or(-1, |d| d.as_nanos().div_ceil(1_000_000).min(libc::c_int::MAX as u128) as libc::c_int)
}

fn pollfd(file: &File, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: file.as_raw_fd(),
        events,
        revents: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::time::Instant;

    fn scratch() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "fleet-infra-wait-{}",
            hex_encode(&random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir(&p).unwrap();
        p
    }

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

    #[test]
    fn failed_wake_open_closes_the_first_descriptor() {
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
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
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
