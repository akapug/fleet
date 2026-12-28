//! One thread per admitted connection (kept for the next one where the caller asks), call-pool and wait-pool limits from caller settings,
//! the kernel's word on who dialled (SO_PEERCRED) read on every connection before anything else,
//! deep socket paths past `sun_path` through `/proc/self/fd`, abandoned-socket cleanup,
//! `0600` socket permissions, a poll(2)-paced accept loop that never sets the listening socket's
//! blocking mode (a held socket is one open file shared with the front it replaces) and sees a stop
//! within one tick, bounded drain, and device/inode-checked socket unlink.

use crate::peer::{effective_uid, peer_credentials};

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The descriptor a service manager passes a socket on (sd_listen_fds' SD_LISTEN_FDS_START), and the one a front hands
/// its listening socket to its successor on.
pub const LISTEN_FD: RawFd = 3;

/// `struct sockaddr_un.sun_path` on Darwin/macOS (104 bytes, its NUL terminator included, vs 108 on Linux).
#[cfg(target_os = "macos")]
pub const SUN_PATH_BYTES: usize = 104;
/// `struct sockaddr_un.sun_path` on Linux (108 bytes, its NUL terminator included, vs 104 on macOS).
#[cfg(not(target_os = "macos"))]
pub const SUN_PATH_BYTES: usize = 108;

/// Maximum time `bind` waits on the sibling `<socket>.bind.lock` before refusing startup.
const BIND_LOCK_WAIT: Duration = Duration::from_secs(5);
const BIND_LOCK_POLL: Duration = Duration::from_millis(10);

/// Limits for one Unix socket accept loop; callers populate every field from settings.
#[derive(Clone, Debug)]
pub struct AcceptLimits {
    pub max_connections: usize,
    pub max_waits: usize,
    pub conn_stack_bytes: usize,
    pub stop_budget: Duration,
    pub stop_drain_fraction: f64,
    pub stop_poll: Duration,
    pub thread_name: String,
}

fn bind_lock_path(socket: &Path) -> PathBuf {
    let mut name = OsString::from(socket.as_os_str());
    name.push(".bind.lock");
    PathBuf::from(name)
}

/// Bind `socket`. An abandoned socket (nobody listening) is cleared; anything else at the path
/// refuses the start. The endpoint is made `0600`, so only this uid reaches it.
///
/// Serialized by a sibling `<socket>.bind.lock` (`LockGuard`) so two daemons racing at startup
/// cannot unlink each other's newly bound live socket.
pub fn bind(socket: &Path) -> Result<UnixListener, String> {
    bind_with_mode(socket, 0o600)
}

/// Bind `socket` with explicit Unix permissions `mode` (e.g. `0o600` for single-user mode, or
/// `0o660` when per-OS-user isolated seats are enrolled and gated by `SO_PEERCRED`).
pub fn bind_with_mode(socket: &Path, mode: u32) -> Result<UnixListener, String> {
    let lock_path = bind_lock_path(socket);
    let _guard = crate::fs::LockGuard::exclusive_until(
        &lock_path,
        Instant::now() + BIND_LOCK_WAIT,
        BIND_LOCK_POLL,
    )
    .map_err(|e| format!("bind lock {}: {e}", lock_path.display()))?;
    if let Ok(meta) = fs::symlink_metadata(socket) {
        let abandoned = meta.file_type().is_socket()
            && matches!(
                via_dir(socket, |p| UnixStream::connect(p).map(drop)),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused
            );
        if !abandoned {
            return Err(format!(
                "{} exists and is not an abandoned socket: is another daemon serving?",
                socket.display()
            ));
        }
        fs::remove_file(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    }
    let listener = via_dir(socket, |p| UnixListener::bind(p))
        .map_err(|e| format!("bind {}: {e}", socket.display()))?;
    if let Err(e) = fs::set_permissions(socket, fs::Permissions::from_mode(mode)) {
        let _ = shutdown_unix_listener(&listener);
        let _ = fs::remove_file(socket);
        return Err(format!("{}: {e}", socket.display()));
    }
    Ok(listener)
}

/// The socket's `(device, inode)`, so a stop unlinks only the endpoint this listener made.
pub fn identity(socket: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(socket)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

/// Unlink `socket` if it is still the one with `made`'s identity.
pub fn unlink_own(socket: &Path, made: Option<(u64, u64)>) {
    if made.is_some() && identity(socket) == made {
        let _ = fs::remove_file(socket);
    }
}

/// Run `op` on `socket`, through `/proc/self/fd/N/<name>` on Linux when the path is past `sun_path`.
/// On macOS, `/proc/self/fd` does not exist, so paths at or past `SUN_PATH_BYTES` (104, leaving 103
/// path bytes before the NUL terminator) fail with `InvalidInput`.
pub fn via_dir<T>(socket: &Path, op: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    if socket.as_os_str().len() < SUN_PATH_BYTES {
        return op(socket);
    }
    #[cfg(target_os = "macos")]
    {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unix socket path exceeds macOS {}-byte limit ({} bytes): {}",
                SUN_PATH_BYTES - 1,
                socket.as_os_str().len(),
                socket.display()
            ),
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let parent = socket
            .parent()
            .ok_or_else(|| io::Error::other("socket has no directory"))?;
        let name = socket
            .file_name()
            .ok_or_else(|| io::Error::other("socket has no name"))?;
        let dir = fs::File::open(parent)?;
        let short = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name);
        let out = op(&short);
        drop(dir);
        out
    }
}

/// Connect to `socket`, however long its path.
pub fn connect(socket: &Path) -> io::Result<UnixStream> {
    via_dir(socket, |p| UnixStream::connect(p))
}

/// Who dialled, by the kernel's word (SO_PEERCRED, captured when the connection was made): the served uid (the acceptor's own effective one) or another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Same,
    Other(u32),
}

impl Peer {
    /// The peer of `stream` against the uid a socket serves.
    pub fn of(stream: &UnixStream, served: u32) -> io::Result<Peer> {
        let uid = peer_credentials(stream)?.uid();
        Ok(if uid == served {
            Peer::Same
        } else {
            Peer::Other(uid)
        })
    }

    /// Whether this peer is admitted to the socket handler at all: always true for `Peer::Same`,
    /// and for `Peer::Other(uid)` only when `admit_other(uid)` confirms `uid` is enrolled.
    pub fn admitted(self, admit_other: impl FnOnce(u32) -> bool) -> bool {
        match self {
            Peer::Same => true,
            Peer::Other(uid) => admit_other(uid),
        }
    }

    pub fn caller_checked<T>(
        self,
        admit_other: impl FnOnce(u32) -> bool,
        proved: impl FnOnce() -> Option<T>,
        matches_uid: impl FnOnce(u32, &T) -> bool,
    ) -> Option<T> {
        match self {
            Peer::Same => proved(),
            Peer::Other(uid) => {
                if !admit_other(uid) {
                    return None;
                }
                let caller = proved()?;
                matches_uid(uid, &caller).then_some(caller)
            }
        }
    }
}

const PARK_ACTIVE: u8 = 0;
const PARK_PENDING: u8 = 1;
const PARK_DONE: u8 = 2;

fn drain_budget(budget: Duration, fraction: f64) -> Duration {
    if !fraction.is_finite() || fraction <= 0.0 {
        return Duration::ZERO;
    }
    Duration::try_from_secs_f64(budget.as_secs_f64() * fraction).unwrap_or(budget)
}

/// One admitted call's place: in the call pool until a long-poll op parks it in the wait pool.
/// Dropping the last `Arc<AdmissionSlot>` releases whichever pool currently holds it. It carries
/// the connection's peer, read by the acceptor before admission.
pub struct AdmissionSlot {
    acceptor: Arc<Acceptor>,
    park_state: AtomicU8,
    peer: Peer,
}

impl AdmissionSlot {
    /// Who dialled this connection (see [`Peer`]).
    pub fn peer(&self) -> Peer {
        self.peer
    }

    /// Move this slot from the call pool to the wait pool. Returns `false` if the wait pool is full.
    pub fn park(&self) -> bool {
        loop {
            match self.park_state.compare_exchange(
                PARK_ACTIVE,
                PARK_PENDING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    let acc = &self.acceptor;
                    if acc.waiting.fetch_add(1, Ordering::SeqCst) >= acc.limits.max_waits {
                        acc.waiting.fetch_sub(1, Ordering::SeqCst);
                        self.park_state.store(PARK_ACTIVE, Ordering::SeqCst);
                        return false;
                    }
                    self.park_state.store(PARK_DONE, Ordering::SeqCst);
                    acc.active.fetch_sub(1, Ordering::SeqCst);
                    return true;
                }
                Err(PARK_DONE) => return true,
                Err(_) => std::thread::yield_now(),
            }
        }
    }
}

impl Drop for AdmissionSlot {
    fn drop(&mut self) {
        let parked = self.park_state.load(Ordering::SeqCst) == PARK_DONE;
        let pool = if parked { &self.acceptor.waiting } else { &self.acceptor.active };
        pool.fetch_sub(1, Ordering::SeqCst);
        // Only a call that ends in the call pool ran there to its end: a parked wait's end (its timeout, or a wake) holds
        // no call-pool place, so it proves nothing about the calls that hold them (Acceptor::finished).
        if !parked {
            self.acceptor.finished.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// What the accept loop runs at the top of each of its turns ([`Acceptor::on_turn`]), handed the acceptor.
pub type TurnHook = Box<dyn Fn(&Acceptor) + Send + Sync>;

/// Shared Unix socket acceptor with call-pool / wait-pool admission and graceful drain.
pub struct Acceptor {
    socket: PathBuf,
    listener: UnixListener,
    made: Option<(u64, u64)>,
    limits: AcceptLimits,
    /// The uid this socket serves: the process's effective uid when the acceptor was made.
    uid: u32,
    active: AtomicUsize,
    waiting: AtomicUsize,
    draining: AtomicBool,
    drain_deadline: Mutex<Option<Instant>>,
    closing: AtomicBool,
    /// Notify a handover as soon as the accept loop leaves, even in the middle of a drain poll.
    looping: (Mutex<bool>, Condvar),
    /// What the accept loop runs at the top of each turn ([`Acceptor::on_turn`]): a dial taken, or a poll stride with none.
    turned: OnceLock<TurnHook>,
    /// Admitted calls that ran to their end in the call pool since the acceptor was made: the call pool's progress.
    finished: AtomicU64,
    /// How many threads whose connection ended wait for the next one ([`Acceptor::keep_threads`]).
    kept_threads: AtomicUsize,
    /// True once [`Acceptor::spawn_holding`] lent this listener to a child process, so [`Drop`] never shuts it down.
    handed: AtomicBool,
}

impl Drop for Acceptor {
    fn drop(&mut self) {
        if self.made.is_some() && !*self.handed.get_mut() {
            let _ = shutdown_unix_listener(&self.listener);
        }
    }
}

/// Marks the accept loop out on every way `serve_draining` returns.
struct Looping<'a>(&'a (Mutex<bool>, Condvar));

impl Drop for Looping<'_> {
    fn drop(&mut self) {
        let (running, left) = self.0;
        *running.lock().unwrap_or_else(|e| e.into_inner()) = false;
        left.notify_all();
    }
}

/// How long a kept thread waits for its next call before it ends.
const KEPT_THREAD_IDLE: Duration = Duration::from_secs(10);

type Call = (Arc<AdmissionSlot>, UnixStream);

struct Kept<T> {
    waiting: usize,
    calls: VecDeque<T>,
    closed: bool,
}

/// Threads whose call ended and that wait for the next one (a connection, a duty's body). `calls` never holds more than
/// `waiting`, so a call handed over always has a waiting thread, and none ever stands behind a call that runs.
pub struct KeptThreads<T>(Mutex<Kept<T>>, Condvar);

impl<T> Default for KeptThreads<T> {
    fn default() -> Self {
        Self(Mutex::new(Kept { waiting: 0, calls: VecDeque::new(), closed: false }), Condvar::new())
    }
}

impl<T: Send + 'static> KeptThreads<T> {
    /// Run `each` on `call` now: on a thread that waits, else on a new one from `fresh`. A thread whose `each` said true
    /// waits a few seconds for the next call when fewer than `most` do.
    pub fn run<F>(self: &Arc<Self>, call: T, most: usize, fresh: std::thread::Builder, each: F) -> io::Result<()>
    where
        F: Fn(T) -> bool + Send + 'static,
    {
        let Some(call) = self.hand(call) else { return Ok(()) };
        let kept = Arc::clone(self);
        fresh.spawn(move || {
            let mut call = Some(call);
            while let Some(now) = call.take() {
                if !each(now) {
                    return;
                }
                call = kept.next(most);
            }
        })?;
        Ok(())
    }
}

impl<T> KeptThreads<T> {
    fn lock(&self) -> std::sync::MutexGuard<'_, Kept<T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Give `call` to a waiting thread, or back when none is free for it.
    fn hand(&self, call: T) -> Option<T> {
        let mut kept = self.lock();
        if kept.waiting <= kept.calls.len() {
            return Some(call);
        }
        kept.calls.push_back(call);
        self.1.notify_one();
        None
    }

    /// The next call for a thread whose last one ended; None ends the thread.
    fn next(&self, most: usize) -> Option<T> {
        let mut kept = self.lock();
        if kept.closed || kept.waiting >= most {
            return None;
        }
        kept.waiting += 1;
        let (mut kept, _) = self
            .1
            .wait_timeout_while(kept, KEPT_THREAD_IDLE, |k| k.calls.is_empty() && !k.closed)
            .unwrap_or_else(|e| e.into_inner());
        kept.waiting -= 1;
        kept.calls.pop_front()
    }
}

/// Ends the waiting threads on every way `serve_draining` returns: they hold the handler, and with it the service.
struct Close(Arc<KeptThreads<Call>>);

impl Drop for Close {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0 .1.notify_all();
    }
}

impl Acceptor {
    /// Bind a fresh Unix socket at `socket` and return its acceptor.
    pub fn bind(socket: PathBuf, limits: AcceptLimits) -> Result<Arc<Self>, String> {
        Self::bind_with_mode(socket, 0o600, limits)
    }

    /// Bind a fresh Unix socket at `socket` with permissions `mode` and return its acceptor.
    pub fn bind_with_mode(socket: PathBuf, mode: u32, limits: AcceptLimits) -> Result<Arc<Self>, String> {
        let listener = bind_with_mode(&socket, mode)?;
        let made = identity(&socket);
        Ok(Self::from_listener(socket, listener, made, limits))
    }

    /// Wrap an already-bound or inherited (`sd_listen_fds`) listener.
    pub fn from_listener(
        socket: PathBuf,
        listener: UnixListener,
        made: Option<(u64, u64)>,
        limits: AcceptLimits,
    ) -> Arc<Self> {
        Arc::new(Self {
            socket,
            listener,
            made,
            limits,
            uid: effective_uid(),
            active: AtomicUsize::new(0),
            waiting: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            drain_deadline: Mutex::new(None),
            closing: AtomicBool::new(false),
            looping: (Mutex::new(false), Condvar::new()),
            turned: OnceLock::new(),
            finished: AtomicU64::new(0),
            kept_threads: AtomicUsize::new(0),
            handed: AtomicBool::new(false),
        })
    }

    /// Run `turn` on the accept loop's own thread at the top of each of its turns: once per dial it takes, and once per
    /// `stop_poll` stride while none comes. It runs only while the loop turns, so a loop held anywhere (a handler that
    /// blocks it, a thread spawn that stalls) runs it no more: it is the proof the loop is serving (a front's systemd
    /// watchdog keepalive). It is handed this acceptor, whose [`Acceptor::saturated`] and [`Acceptor::finished`] say
    /// whether the call pool is moving. It must be cheap and bound its own I/O. One per acceptor; false when one is
    /// already set.
    pub fn on_turn(&self, turn: impl Fn(&Acceptor) + Send + Sync + 'static) -> bool {
        self.turned.set(Box::new(turn)).is_ok()
    }

    /// Let up to `most` threads whose connection ended wait a few seconds for the next one, so a steady stream of short
    /// calls starts no thread each. Only for a handler that leaves nothing in thread-local state. Set it before serving.
    pub fn keep_threads(&self, most: usize) {
        self.kept_threads.store(most, Ordering::SeqCst);
    }

    /// Every admitted call's place is taken: the next dial is handed to `full`, not to a call.
    pub fn saturated(&self) -> bool {
        self.active.load(Ordering::SeqCst) >= self.limits.max_connections
    }

    /// Admitted calls that ran to their end in the call pool (their place let go from it, never parked) since this acceptor
    /// was made. A parked wait's end is not counted: it holds no call-pool place, so a pool whose every thread is stuck
    /// while parked waits time out beside it has finished nothing. While this does not move and the pool is saturated, no
    /// call is being answered.
    pub fn finished(&self) -> u64 {
        self.finished.load(Ordering::SeqCst)
    }

    /// Accept connections until `stop()` is called. Each connection's peer is read first; one whose
    /// credentials do not read is closed unanswered and takes no slot. Each admitted connection runs
    /// `handle` on its own thread, its peer on its slot; dials past `max_connections` are closed
    /// unanswered. Parked waits do not count against `max_connections`.
    pub fn serve<F>(self: &Arc<Self>, handle: F) -> io::Result<()>
    where
        F: Fn(Arc<AdmissionSlot>, UnixStream) + Send + Sync + 'static,
    {
        self.serve_refusing(handle, drop)
    }

    pub fn serve_refusing<F, R>(self: &Arc<Self>, handle: F, full: R) -> io::Result<()>
    where
        F: Fn(Arc<AdmissionSlot>, UnixStream) + Send + Sync + 'static,
        R: Fn(UnixStream),
    {
        self.serve_draining(handle, full, |stream, _, _| drop(stream))
    }

    pub fn serve_draining<F, R, D>(
        self: &Arc<Self>,
        handle: F,
        full: R,
        on_draining: D,
    ) -> io::Result<()>
    where
        F: Fn(Arc<AdmissionSlot>, UnixStream) + Send + Sync + 'static,
        R: Fn(UnixStream),
        D: Fn(UnixStream, Peer, Duration),
    {
        let handle = Arc::new(handle);
        *self.looping.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        let _looping = Looping(&self.looping);
        let most = self.kept_threads.load(Ordering::SeqCst);
        let kept = Arc::new(KeptThreads::default());
        let _close = Close(Arc::clone(&kept));
        let mut last_emfile_log: Option<Instant> = None;
        loop {
            if self.closing.load(Ordering::SeqCst) {
                break;
            }
            if let Some(turn) = self.turned.get() {
                turn(self);
            }
            match self.dialled(self.tick()) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    eprintln!("{}: poll: {e}", self.limits.thread_name);
                    std::thread::sleep(self.tick());
                    continue;
                }
            }
            if self.closing.load(Ordering::SeqCst) {
                break;
            }
            let stream = match self.listener.accept() {
                Ok((stream, _)) => {
                    last_emfile_log = None;
                    stream
                }
                // Another holder of the shared socket took the dial first, or a signal: wait for the next.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue
                }
                Err(e) if crate::nofile::is_fd_exhausted(&e) => {
                    if last_emfile_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                        eprintln!("{}", crate::nofile::format_accept_emfile(&self.limits.thread_name, &e));
                        last_emfile_log = Some(Instant::now());
                    }
                    std::thread::sleep(self.tick().max(Duration::from_millis(50)));
                    continue;
                }
                Err(e) => {
                    eprintln!("{}: accept: {e}", self.limits.thread_name);
                    std::thread::sleep(self.tick());
                    continue;
                }
            };
            let Ok(peer) = Peer::of(&stream, self.uid) else {
                continue;
            };
            if self.draining.load(Ordering::SeqCst) {
                on_draining(stream, peer, self.remaining_drain());
                continue;
            }
            if self.active.fetch_add(1, Ordering::SeqCst) >= self.limits.max_connections {
                self.active.fetch_sub(1, Ordering::SeqCst);
                full(stream);
                continue;
            }
            if self.draining.load(Ordering::SeqCst) {
                self.active.fetch_sub(1, Ordering::SeqCst);
                on_draining(stream, peer, self.remaining_drain());
                continue;
            }
            let slot = Arc::new(AdmissionSlot {
                acceptor: Arc::clone(self),
                park_state: AtomicU8::new(PARK_ACTIVE),
                peer,
            });
            let cb = Arc::clone(&handle);
            let fresh = std::thread::Builder::new()
                .name(self.limits.thread_name.clone())
                .stack_size(self.limits.conn_stack_bytes);
            let spawned = kept.run((slot, stream), most, fresh, move |(slot, stream)| {
                cb(slot, stream);
                true
            });
            if let Err(e) = spawned {
                eprintln!(
                    "{}: no thread for a connection: {e}",
                    self.limits.thread_name
                );
            }
        }
        Ok(())
    }

    /// How long the accept loop waits for a dial before it looks at `closing` again: the stop's own stride, never zero.
    fn tick(&self) -> Duration {
        self.limits.stop_poll.max(Duration::from_millis(1))
    }

    /// Whether a dial waits on the listener, within `within`.
    #[allow(unsafe_code)]
    fn dialled(&self, within: Duration) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = libc::c_int::try_from(within.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one pollfd that lives across the call, naming a descriptor this acceptor owns for its whole life.
        let rc = unsafe { libc::poll(&mut fd, 1, ms) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(e)
            };
        }
        Ok(rc > 0)
    }

    /// Remaining time in the drain window: `Duration::ZERO` once it has elapsed, and the whole window before
    /// [`Acceptor::drain_and_stop`] starts it. A service that drains answers `DRAINING` from the first step of its stop,
    /// which may spend seconds (cancelling remote jobs) before it reaches this acceptor; a dial in that span faces the
    /// whole window, never a `wait_s` of 0 that sends its client straight back.
    pub fn remaining_drain(&self) -> Duration {
        match self.drain_deadline.lock().ok().and_then(|g| *g) {
            Some(until) => until.saturating_duration_since(Instant::now()),
            None => drain_budget(self.limits.stop_budget, self.limits.stop_drain_fraction),
        }
    }

    /// Mark this acceptor draining immediately so new dials receive `DRAINING` before
    /// [`Self::drain_and_stop`] starts its wait window (e.g. while a service stops background work).
    pub fn mark_draining(&self) {
        self.draining.store(true, Ordering::SeqCst);
    }

    /// Start the drain clock now. Multiple listeners stopping together share the service's
    /// deadline, without extending an earlier deadline or a shorter per-listener budget.
    pub fn mark_draining_until(&self, deadline: Instant) {
        let local = Instant::now().checked_add(drain_budget(self.limits.stop_budget, self.limits.stop_drain_fraction));
        let until = local.map_or(deadline, |u| u.min(deadline));
        let mut guard = self.drain_deadline.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(guard.map_or(until, |u| u.min(until)));
        self.mark_draining();
    }

    /// Enter draining mode while keeping the accept loop alive so [`Acceptor::serve_draining`]
    /// answers new dials with `DRAINING` + remaining wait until in-flight active and parked calls
    /// finish or `stop_budget * stop_drain_fraction` elapses; then stop accepting (the accept loop sees it
    /// within one tick) and unlink the socket if this acceptor created it.
    pub fn drain_and_stop(&self) {
        let drain = drain_budget(self.limits.stop_budget, self.limits.stop_drain_fraction);
        let now = Instant::now();
        let effective_until = match (now.checked_add(drain), self.drain_deadline.lock()) {
            (Some(u), Ok(mut guard)) => Some(*guard.get_or_insert(u)),
            (None, Ok(guard)) => *guard,
            (u, Err(_)) => u,
        };
        let drain = effective_until.map_or(drain, |u| u.saturating_duration_since(now));
        self.draining.store(true, Ordering::SeqCst);
        while (self.active.load(Ordering::SeqCst) > 0 || self.waiting.load(Ordering::SeqCst) > 0)
            && effective_until.is_none_or(|u| Instant::now() < u)
        {
            let step = effective_until.map_or(self.limits.stop_poll, |u| {
                self.limits.stop_poll.min(u.saturating_duration_since(Instant::now()))
            });
            std::thread::sleep(step);
        }
        self.closing.store(true, Ordering::SeqCst);
        self.finish_drain("drain_and_stop", drain);
    }

    /// Stop accepting new connections (`serve()` sees it within one tick), drain active calls up to
    /// `stop_budget * stop_drain_fraction`, and unlink the socket if this acceptor created it.
    pub fn stop(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let drain = drain_budget(self.limits.stop_budget, self.limits.stop_drain_fraction);
        let until = Instant::now().checked_add(drain);
        while self.active.load(Ordering::SeqCst) > 0 && until.is_none_or(|u| Instant::now() < u) {
            let step = until.map_or(self.limits.stop_poll, |u| {
                self.limits.stop_poll.min(u.saturating_duration_since(Instant::now()))
            });
            std::thread::sleep(step);
        }
        self.finish_drain("stop", drain);
    }

    fn finish_drain(&self, phase: &str, drain: Duration) {
        // Slots can still hold an already answered body, and parked waits live outside the active pool. Neither
        // counter proves that a reply was dropped, or that the work will not finish before the process exits.
        let active = self.active();
        let waiting = self.waiting();
        unlink_own(&self.socket, self.made);
        if active > 0 || waiting > 0 {
            use std::io::Write;
            let _ = writeln!(
                io::stderr(),
                "{}: {phase}: {active} active and {waiting} parked at the end of the drain (budget {:.2} s); pending replies may be cut on exit",
                self.limits.thread_name,
                drain.as_secs_f64()
            );
        }
    }

    /// Admitted calls currently in the active call pool (excluding parked waits).
    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Long-poll calls currently parked in the wait pool.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// Stop accepting and wait, at most `within`, until the accept loop has left (it sees the stop within one tick, with no
    /// dial to wake it). Admitted calls run on, and a later `stop` drains them. A handover gives the socket to the next
    /// holder only once this one takes no dial from it, so two never accept at once. True when the loop is out (or never
    /// ran).
    pub fn close(&self, within: Duration) -> bool {
        self.closing.store(true, Ordering::SeqCst);
        // A queued dial wakes poll(2). It must also wake the closer via Looping::drop, or the
        // successor stays behind its gate for a full tick with nobody answering that dial.
        let (running, left) = &self.looping;
        let guard = running.lock().unwrap_or_else(|e| e.into_inner());
        let (running, _) = left
            .wait_timeout_while(guard, within, |running| *running)
            .unwrap_or_else(|e| e.into_inner());
        !*running
    }

    /// Whether the listening socket was passed in (a service manager holds it) rather than bound here: only a passed
    /// socket outlives this acceptor's stop, which unlinks one it bound.
    pub fn passed(&self) -> bool {
        self.made.is_none()
    }

    /// Spawn `cmd` holding this acceptor's listening socket as descriptor [`LISTEN_FD`], where a service manager passes
    /// one; the caller names `LISTEN_PID`/`LISTEN_FDS` for the program it runs. Both processes then hold one open
    /// socket, so a dial queues on it whichever of them accepts it.
    #[allow(unsafe_code)]
    pub fn spawn_holding(&self, cmd: &mut Command) -> io::Result<Child> {
        use std::os::unix::process::CommandExt;
        // From here a child may hold the listening socket: Drop must leave it listening.
        self.handed.store(true, Ordering::SeqCst);
        let fd = self.listener.as_raw_fd();
        // SAFETY: the hook runs in the forked child before exec and calls only fcntl(2) and dup2(2), both
        // async-signal-safe, on a descriptor this acceptor holds open for its whole life.
        unsafe {
            cmd.pre_exec(move || {
                crate::nofile::restore_current_process_after_fork();
                if fd == LISTEN_FD {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else if libc::dup2(fd, LISTEN_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
    }

    /// Whether `stop()` has been called.
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

}


/// A copy of the passed listening socket (descriptor [`LISTEN_FD`]), close-on-exec, held beside the acceptor that adopts
/// descriptor 3 and closes it when dropped: a start that fails once it holds the socket alone can still hand it on
/// ([`exec_holding`]), so the socket is never left with no process to answer it.
#[allow(unsafe_code)]
pub fn hold_listen_fd() -> io::Result<OwnedFd> {
    // SAFETY: fcntl(F_DUPFD_CLOEXEC) makes a new descriptor numbered 10 or above for the one at LISTEN_FD; it reads and
    // writes no memory of ours.
    let fd = unsafe { libc::fcntl(LISTEN_FD, libc::F_DUPFD_CLOEXEC, 10) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just made by this process and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Replace this process with `cmd`, `held` as its descriptor [`LISTEN_FD`] (the pid stays, so `LISTEN_PID` is this
/// process's own); the caller names `LISTEN_PID`/`LISTEN_FDS`. Returns only the error that stopped the exec.
#[allow(unsafe_code)]
pub fn exec_holding(cmd: &mut Command, held: &OwnedFd) -> io::Error {
    use std::os::unix::process::CommandExt;
    let fd = held.as_raw_fd();
    // SAFETY: the hook runs just before exec and calls only dup2(2), async-signal-safe, on a descriptor this process holds;
    // dup2 leaves the new descriptor without FD_CLOEXEC.
    unsafe {
        cmd.pre_exec(move || {
            crate::nofile::restore_current_process_after_fork();
            if libc::dup2(fd, LISTEN_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.exec()
}

/// Shut down a listening `TcpListener` (`shutdown(SHUT_RDWR)`) so the kernel transitions the
/// underlying socket out of `TCP_LISTEN` immediately, even if a concurrently forked child still
/// holds an inherited `SOCK_CLOEXEC` duplicate of the descriptor until `execve(2)`.
#[allow(unsafe_code)]
pub fn shutdown_tcp_listener(listener: &std::net::TcpListener) -> io::Result<()> {
    // SAFETY: `listener` owns a live socket descriptor for the duration of this call;
    // `shutdown(2)` takes only the descriptor and mode and dereferences no pointers.
    let rc = unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Shut down a listening `UnixListener` (`shutdown(SHUT_RDWR)`) so the kernel sets `RCV_SHUTDOWN`
/// on the underlying `AF_UNIX` socket immediately and subsequent `connect(2)` probes fail with
/// `ECONNREFUSED`, even if a concurrently forked child still holds an inherited `SOCK_CLOEXEC`
/// duplicate of the descriptor until `execve(2)`.
#[allow(unsafe_code)]
pub fn shutdown_unix_listener(listener: &UnixListener) -> io::Result<()> {
    // SAFETY: `listener` owns a live socket descriptor for the duration of this call;
    // `shutdown(2)` takes only the descriptor and mode and dereferences no pointers.
    let rc = unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testwait::{until, HANG};
    use std::io::{Read, Write};
    use std::sync::mpsc;

    fn test_limits(max_connections: usize, max_waits: usize) -> AcceptLimits {
        AcceptLimits {
            max_connections,
            max_waits,
            conn_stack_bytes: 512 << 10,
            stop_budget: Duration::from_secs(2),
            stop_drain_fraction: 0.5,
            stop_poll: Duration::from_millis(10),
            thread_name: "test-conn".into(),
        }
    }

    /// A thread whose connection ended serves a later one, and a connection never waits behind one that still runs.
    /// danger: stuck: without it a call can stand in line behind a held one with no thread to take it.
    #[test]
    fn a_kept_thread_serves_the_next_connection_and_never_makes_one_wait() {
        let dir = std::env::temp_dir().join(format!("g5kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("kept.sock");
        let acc = Acceptor::bind(sock.clone(), test_limits(8, 1)).unwrap();
        acc.keep_threads(2);
        let (ran, ids) = mpsc::channel();
        let serving = Arc::clone(&acc);
        let served = std::thread::spawn(move || {
            serving.serve(move |_slot, mut stream| {
                let _ = ran.send(std::thread::current().id());
                let _ = stream.read(&mut [0u8; 1]);
            })
        });
        let dial = || {
            let conn = connect(&sock).unwrap();
            (conn, ids.recv_timeout(HANG).expect("the call started"))
        };
        let (_, first) = dial();
        until("an ended call's thread to serve another", || dial().1 == first);
        let held: Vec<_> = (0..6).map(|_| dial()).collect();
        let distinct: std::collections::HashSet<_> = held.iter().map(|(_, id)| *id).collect();
        assert_eq!(distinct.len(), held.len(), "each held call has a thread of its own");
        drop(held);
        acc.stop();
        served.join().unwrap().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// The turn hook runs on the accept loop itself: on idle poll strides and on each dial, and never while the loop is
    /// held (here by a `full` handler that blocks it), so a keepalive sent from it stops when the loop stops.
    #[test]
    fn on_turn_runs_each_turn_of_the_loop_and_not_while_it_is_held() {
        let dir = std::env::temp_dir().join(format!("g5turn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("turn.sock");
        let acc = Acceptor::bind(sock.clone(), test_limits(1, 1)).unwrap();
        let turns = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&turns);
        let loop_thread = Arc::new(Mutex::new(None));
        let seen_on = Arc::clone(&loop_thread);
        assert!(acc.on_turn(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            *seen_on.lock().unwrap() = Some(std::thread::current().id());
        }));
        assert!(!acc.on_turn(|_| {}), "one turn hook per acceptor");
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let (unhold_tx, unhold_rx) = mpsc::channel::<()>();
        let (busy_tx, busy_rx) = mpsc::channel::<()>();
        let busy_rx = Arc::new(Mutex::new(busy_rx));
        let serving = Arc::clone(&acc);
        let t = std::thread::spawn(move || {
            let id = std::thread::current().id();
            let r = serving.serve_refusing(
                move |_slot, _stream| {
                    let _ = busy_rx.lock().unwrap().recv();
                },
                move |_stream| {
                    let _ = held_tx.send(());
                    let _ = unhold_rx.recv();
                },
            );
            (id, r)
        });
        // Idle: the loop turns once per stop_poll stride (10 ms) with no dial.
        until("the idle loop turns", || turns.load(Ordering::SeqCst) >= 5);
        // Busy: one call holds the only slot; the next dial is handed to `full`, which holds the loop.
        let _c1 = UnixStream::connect(&sock).unwrap();
        let _c2 = UnixStream::connect(&sock).unwrap();
        held_rx.recv_timeout(HANG).expect("the second dial reached full");
        assert!(acc.saturated(), "the only slot is taken");
        assert_eq!(acc.finished(), 0, "no call has finished");
        let at_hold = turns.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(turns.load(Ordering::SeqCst), at_hold, "no turn runs while the loop is held");
        let _ = unhold_tx.send(());
        until("the loop turns again once let go", || turns.load(Ordering::SeqCst) >= at_hold + 5);
        let _ = busy_tx.send(());
        until("the finished call lets its slot go", || acc.finished() == 1);
        assert!(!acc.saturated());
        acc.stop();
        let (id, r) = t.join().unwrap();
        r.unwrap();
        assert_eq!(*loop_thread.lock().unwrap(), Some(id), "the hook runs on the accept loop's own thread");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parked_wait_frees_call_pool_and_respects_wait_cap() {
        let dir = std::env::temp_dir().join(format!("g5acc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("test.sock");
        let acc = Acceptor::bind(sock.clone(), test_limits(1, 1)).unwrap();

        let (parked_tx, parked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let serving = Arc::clone(&acc);
        let rx_clone = Arc::clone(&release_rx);
        let t = std::thread::spawn(move || {
            serving.serve(move |slot, mut stream| {
                let mut cmd = [0u8; 1];
                if stream.read_exact(&mut cmd).is_err() {
                    return;
                }
                match cmd[0] {
                    b'W' => {
                        if !slot.park() {
                            let _ = stream.write_all(b"F");
                            return;
                        }
                        let _ = parked_tx.send(());
                        let _ = rx_clone.lock().unwrap().recv();
                        let _ = stream.write_all(b"O");
                    }
                    b'P' => {
                        let same = slot.peer() == Peer::Same;
                        let _ = stream.write_all(if same { b"P" } else { b"X" });
                    }
                    _ => {}
                }
            })
        });

        // Connection 1 parks in the wait pool (max_connections=1, max_waits=1).
        let mut c1 = UnixStream::connect(&sock).unwrap();
        c1.write_all(b"W").unwrap();
        parked_rx.recv_timeout(HANG).unwrap();
        assert_eq!(acc.active(), 0);
        assert_eq!(acc.waiting(), 1);

        // Connection 2 sends a fast op while c1 is parked; must succeed despite max_connections=1, and its
        // slot names this process's own uid as the peer (the kernel's SO_PEERCRED, read at accept).
        let mut c2 = UnixStream::connect(&sock).unwrap();
        c2.set_read_timeout(Some(HANG)).unwrap();
        c2.write_all(b"P").unwrap();
        let mut resp = [0u8; 1];
        c2.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"P");
        // c2's handler writes its answer before it returns and drops its slot, so the call pool can still hold it when
        // the answer is read: a third dial then meets a full pool and is closed (ConnectionReset), not refused a wait.
        until("c2's slot is released", || acc.active() == 0);
        assert_eq!(
            acc.active(),
            0,
            "c2's slot is released once its handler returns"
        );
        assert_eq!(acc.finished(), 1, "c2 ran to its end in the call pool");

        // Connection 3 tries to park a second wait; must be refused (max_waits=1).
        let mut c3 = UnixStream::connect(&sock).unwrap();
        c3.set_read_timeout(Some(HANG)).unwrap();
        c3.write_all(b"W").unwrap();
        c3.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"F");
        until("c3 ends in the call pool", || acc.finished() == 2);
        assert_eq!(acc.finished(), 2, "c3, refused a wait, ended in the call pool");

        let _ = release_tx.send(());
        c1.set_read_timeout(Some(HANG)).unwrap();
        c1.read_exact(&mut resp).unwrap();
        assert_eq!(&resp, b"O");
        until("c1's parked slot is let go", || acc.waiting() == 0);
        assert_eq!(acc.waiting(), 0, "c1's parked slot is let go once its handler returns");
        assert_eq!(acc.finished(), 2, "a parked wait's end is no call finished in the call pool");

        acc.stop();
        t.join().unwrap().unwrap();
        assert!(!sock.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_bind_race_never_unlinks_winners_socket() {
        use std::sync::Barrier;

        let dir = std::env::temp_dir().join(format!("g5bindrace-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("race.sock");

        const THREADS: usize = 8;
        const ROUNDS: usize = 20;

        for round in 0..ROUNDS {
            // Seed an abandoned socket so every racing thread enters the abandoned-check + unlink + bind window.
            // Explicitly shut down `stale` before closing it: under parallel test load a sibling thread's
            // pre-exec child (fork..execve) briefly holds a SOCK_CLOEXEC dup of `stale`, keeping the Unix
            // socket in TCP_LISTEN across `drop(stale)` so every racing `bind()` probe connects `Ok` and
            // rejects the socket as live (0 winners, 8 losers).
            let _ = fs::remove_file(&sock);
            let stale = UnixListener::bind(&sock).unwrap();
            #[cfg(target_os = "linux")]
            shutdown_unix_listener(&stale).unwrap();
            #[cfg(not(target_os = "linux"))]
            let _ = shutdown_unix_listener(&stale);
            drop(stale);
            assert!(sock.exists());

            let barrier = Arc::new(Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let b = Arc::clone(&barrier);
                let p = sock.clone();
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    bind(&p)
                }));
            }

            let mut winners = Vec::new();
            let mut loser_errs = Vec::new();
            for h in handles {
                match h.join().unwrap() {
                    Ok(listener) => winners.push(listener),
                    Err(err) => loser_errs.push(err),
                }
            }

            assert_eq!(
                winners.len(),
                1,
                "round {round}: exactly one racing bind must win, got {} winners and {} losers: {loser_errs:?}",
                winners.len(),
                loser_errs.len()
            );
            assert_eq!(loser_errs.len(), THREADS - 1);
            assert!(
                via_dir(&sock, |p| UnixStream::connect(p)).is_ok(),
                "round {round}: winner's socket must remain live and never be unlinked"
            );
            for listener in &winners {
                let _ = shutdown_unix_listener(listener);
            }
            drop(winners);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn via_dir_passes_short_and_boundary_paths_directly_and_handles_long_paths() {
        let dir = std::env::temp_dir().join(format!("g5viadir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // Build a nested directory so a socket inside it reaches at least SUN_PATH_BYTES bytes.
        let mut deep = dir.clone();
        while deep.join("s.sock").as_os_str().len() < SUN_PATH_BYTES {
            deep.push("nested-segment-for-unix-socket-path");
        }
        fs::create_dir_all(&deep).unwrap();

        // Exact boundary: SUN_PATH_BYTES - 1 passes through unchanged without opening the parent.
        let max_direct = PathBuf::from("/".to_owned() + &"a".repeat(SUN_PATH_BYTES - 2));
        assert_eq!(max_direct.as_os_str().len(), SUN_PATH_BYTES - 1);
        let seen = via_dir(&max_direct, |p| Ok(p.to_path_buf())).unwrap();
        assert_eq!(seen, max_direct);

        // Long path (>= SUN_PATH_BYTES): Linux routes through /proc/self/fd and binds/connects;
        // macOS refuses with InvalidInput naming the 103-byte limit.
        let long_sock = deep.join("s.sock");
        assert!(long_sock.as_os_str().len() >= SUN_PATH_BYTES);
        #[cfg(target_os = "macos")]
        {
            let mut called = false;
            let err = via_dir(&long_sock, |_| {
                called = true;
                Ok(())
            })
            .unwrap_err();
            assert!(!called);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert!(
                err.to_string().contains("103"),
                "expected 103-byte limit in error, got: {err}"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            let resolved = via_dir(&long_sock, |p| Ok(p.to_path_buf())).unwrap();
            assert!(
                resolved.starts_with("/proc/self/fd/"),
                "expected /proc/self/fd/ path, got {}",
                resolved.display()
            );
            let listener = bind(&long_sock).unwrap();
            let _conn = connect(&long_sock).unwrap();
            drop(listener);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use crate::testwait::{until, HANG};
    use std::sync::Barrier;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("g5acc-hard-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn limits_with_fraction(stop_drain_fraction: f64, stop_budget: Duration) -> AcceptLimits {
        AcceptLimits {
            max_connections: 4,
            max_waits: 4,
            conn_stack_bytes: 512 << 10,
            stop_budget,
            stop_drain_fraction,
            stop_poll: Duration::from_millis(5),
            thread_name: "hard-conn".into(),
        }
    }

    #[test]
    fn stop_and_close_never_panic_on_non_finite_negative_or_max_durations() {
        let dir = Scratch::new("dur");
        for (idx, frac) in [f64::NAN, -0.5, f64::INFINITY, f64::NEG_INFINITY, 1e300]
            .into_iter()
            .enumerate()
        {
            let sock_a = dir.0.join(format!("a-{idx}.sock"));
            let acc_a =
                Acceptor::bind(sock_a.clone(), limits_with_fraction(frac, Duration::from_millis(5)))
                    .unwrap();
            acc_a.drain_and_stop();
            assert!(!sock_a.exists());

            let sock_b = dir.0.join(format!("b-{idx}.sock"));
            let acc_b =
                Acceptor::bind(sock_b.clone(), limits_with_fraction(frac, Duration::from_millis(5)))
                    .unwrap();
            acc_b.stop();
            assert!(!sock_b.exists());
        }

        let sock_c = dir.0.join("max.sock");
        let acc_c =
            Acceptor::bind(sock_c.clone(), limits_with_fraction(1.0, Duration::MAX)).unwrap();
        assert!(acc_c.close(Duration::MAX));
        acc_c.stop();
        assert!(!sock_c.exists());
    }

    #[test]
    fn concurrent_slot_park_never_underflows_active_or_leaks_waiting() {
        let dir = Scratch::new("park");
        let sock = dir.0.join("park.sock");
        let acc = Acceptor::bind(sock.clone(), limits_with_fraction(0.5, Duration::from_secs(1)))
            .unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let serving = Arc::clone(&acc);
        let server = std::thread::spawn(move || {
            serving.serve(move |slot, _stream| {
                let barrier = Arc::new(Barrier::new(2));
                let s2 = Arc::clone(&slot);
                let b2 = Arc::clone(&barrier);
                let peer = std::thread::spawn(move || {
                    b2.wait();
                    s2.park()
                });
                barrier.wait();
                let r1 = slot.park();
                let r2 = peer.join().unwrap();
                let _ = done_tx.send((r1, r2));
            })
        });

        for _ in 0..16 {
            let _conn = UnixStream::connect(&sock).unwrap();
            let (r1, r2) = done_rx.recv_timeout(HANG).unwrap();
            assert!(r1 && r2);
            until("the parked call lets its slots go", || acc.active() == 0 && acc.waiting() == 0);
            assert_eq!((acc.active(), acc.waiting()), (0, 0));
        }

        acc.stop();
        server.join().unwrap().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shutdown_tcp_listener_stops_listening_even_with_inherited_fd() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _inherited = listener.try_clone().unwrap();
        shutdown_tcp_listener(&listener).unwrap();
        drop(listener);
        let err = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .expect_err("connect must be refused even while an inherited dup fd is still open");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
        let rebound =
            std::net::TcpListener::bind(addr).expect("stopped listener port must be immediately rebindable");
        drop(rebound);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shutdown_unix_listener_stops_listening_even_with_inherited_fd() {
        let dir = Scratch::new("unix-shutdown");
        let sock = dir.0.join("stale.sock");
        let stale = UnixListener::bind(&sock).unwrap();
        let _inherited = stale.try_clone().unwrap();
        shutdown_unix_listener(&stale).unwrap();
        drop(stale);

        let err = UnixStream::connect(&sock)
            .expect_err("connect must be refused even while an inherited dup fd is still open");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::with_capacity(8);
        for _ in 0..8 {
            let b = Arc::clone(&barrier);
            let p = sock.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                bind(&p)
            }));
        }
        let mut winners = Vec::new();
        let mut loser_errs = Vec::new();
        for h in handles {
            match h.join().unwrap() {
                Ok(l) => winners.push(l),
                Err(e) => loser_errs.push(e),
            }
        }
        assert_eq!(
            winners.len(),
            1,
            "exactly one racing bind must win even while an inherited dup fd is still open, got {} winners and {} losers: {loser_errs:?}",
            winners.len(),
            loser_errs.len()
        );
        assert_eq!(loser_errs.len(), 7);
        assert!(via_dir(&sock, |p| UnixStream::connect(p)).is_ok());
        for listener in &winners {
            let _ = shutdown_unix_listener(listener);
        }
        drop(winners);
    }

    #[test]
    fn peer_caller_checked_admits_only_enrolled_matching_uid() {
        assert_eq!(
            Peer::Same.caller_checked(|_| false, || Some("seat-a"), |_, _| false),
            Some("seat-a")
        );
        // Unenrolled Peer::Other never even invokes `proved`.
        let mut proved_called = false;
        let denied = Peer::Other(2001).caller_checked(
            |_| false,
            || {
                proved_called = true;
                Some("seat-a")
            },
            |_, _| true,
        );
        assert_eq!(denied, None);
        assert!(!proved_called, "unenrolled Peer::Other must fail closed before auth");

        // Enrolled UID matching seat -> admitted.
        assert_eq!(
            Peer::Other(2001).caller_checked(|u| u == 2001, || Some("seat-a"), |u, s| u == 2001 && *s == "seat-a"),
            Some("seat-a")
        );
        // Enrolled UID authenticating as a DIFFERENT seat -> refused.
        assert_eq!(
            Peer::Other(2001).caller_checked(|u| u == 2001, || Some("seat-b"), |u, s| u == 2001 && *s == "seat-a"),
            None
        );
        // Peer::admitted gates socket admission.
        assert!(Peer::Same.admitted(|_| false));
        assert!(Peer::Other(2001).admitted(|u| u == 2001));
        assert!(!Peer::Other(2002).admitted(|u| u == 2001));
    }
}
