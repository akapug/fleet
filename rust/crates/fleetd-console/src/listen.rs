//! Network admission, loopback/tailnet validation, connection bounds, and local IPC binding.

use crate::door::OwnerDoor;
use crate::http::{write_http_response, Console, HttpResponse};
use fleetd_infra::accept::shutdown_tcp_listener;
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Which door an accepted stream arrived on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListenerKind { Loopback, Tailnet, TailnetTls, Lan }

/// Validated tailnet listener binding and allowed peer set (always includes the bind IP itself).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TailnetDoor {
    pub bind_ip: IpAddr,
    pub bind_host: String,
    pub allowed_peers: BTreeSet<IpAddr>,
}

pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => { let [a, b, _, _] = v4.octets(); a == 100 && (b & 0xC0) == 64 }
        IpAddr::V6(v6) => matches!(v6.segments(), [0xfd7a, 0x115c, 0xa1e0, ..]),
    }
}

fn strip_brackets(s: &str) -> &str { s.trim_start_matches('[').trim_end_matches(']') }
fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|p| p.into_inner()) }

pub fn validate_tailnet_door(bind: &str, peers: &BTreeSet<IpAddr>) -> Result<Option<TailnetDoor>, String> {
    let clean = bind.trim();
    if clean.is_empty() { return Ok(None); }
    let bind_ip = strip_brackets(clean).parse::<IpAddr>().ok().filter(|&ip| is_tailnet_ip(ip))
        .ok_or_else(|| format!("console.tailnet_bind {clean:?} is not a tailnet address"))?;
    if peers.is_empty() {
        return Err("console.tailnet_bind is set and console.tailnet_peers names no device".to_owned());
    }
    let mut allowed_peers = BTreeSet::new();
    for &peer in peers {
        if !is_tailnet_ip(peer) { return Err(format!("console.tailnet_peers {peer} is not a tailnet address")); }
        allowed_peers.insert(normalize_ip(peer));
    }
    let norm_bind = normalize_ip(bind_ip);
    allowed_peers.insert(norm_bind);
    Ok(Some(TailnetDoor { bind_ip: norm_bind, bind_host: norm_bind.to_string(), allowed_peers }))
}

/// Normalize IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to their IPv4 form.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

pub fn is_loopback_peer(ip: IpAddr) -> bool { normalize_ip(ip).is_loopback() }

/// True when `name` (without brackets or port) names a loopback host.
pub fn is_loopback_name(name: &str) -> bool {
    let lower = strip_brackets(name.trim()).to_ascii_lowercase();
    lower == "localhost" || lower.parse::<IpAddr>().is_ok_and(is_loopback_peer)
}

/// Split an HTTP `Host` header into `(lowercase_host_without_brackets, Option<port>)`.
pub fn split_host(host: &str) -> Option<(String, Option<u16>)> {
    let raw = host.trim();
    if raw.is_empty() || raw.bytes().any(|b| matches!(b, b'@' | b'/' | b'\\' | b'?' | b'#' | b' ' | b'\t' | b'\r' | b'\n')) {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let end = rest.find(']')?;
        let (name, tail) = (rest[..end].to_ascii_lowercase(), &rest[end + 1..]);
        let port = if tail.is_empty() { None } else { Some(tail.strip_prefix(':')?.parse::<u16>().ok()?) };
        return Some((name, port));
    }
    if raw.matches(':').count() == 1 {
        let (name, port) = raw.rsplit_once(':')?;
        return (!name.is_empty()).then_some((name.to_ascii_lowercase(), Some(port.parse::<u16>().ok()?)));
    }
    Some((raw.to_ascii_lowercase(), None))
}

/// Format a host name for URL/Origin comparison (wrapping IPv6 literals in `[...]`).
pub fn host_printable(name: &str) -> String {
    let clean = strip_brackets(name);
    if clean.contains(':') { format!("[{clean}]") } else { clean.to_owned() }
}

/// The console's own name, `console.host_name`: `fleet-{hostname}.localhost` by default. A browser resolves every
/// `*.localhost` name to loopback itself, with no DNS and no /etc/hosts (RFC 6761 section 6.3), so the name reaches
/// the loopback listener and stays private to this machine.
pub const DEFAULT_HOST_NAME: &str = "fleet-{hostname}.localhost";

/// The suffix `console.host_name` must carry: a name only loopback answers.
pub const HOST_NAME_SUFFIX: &str = ".localhost";

/// The suffix `console.lan_name` must carry: a multicast DNS name the LAN resolves (RFC 6762).
pub const LAN_NAME_SUFFIX: &str = ".local";

/// Public MagicDNS suffix only, built as in fleetd-release's export::scrub::has_tailnet_hit.
pub const TAILNET_NAME_SUFFIX: &str = concat!(".ts", ".net");

/// This machine's short host name as one DNS label: the kernel's node name up to its first dot, lowercased, every
/// character outside `[a-z0-9-]` dropped. Empty when the name cannot be read.
pub fn machine_short_hostname() -> String {
    #[cfg(target_os = "linux")]
    {
        ["/proc/sys/kernel/hostname", "/etc/hostname"].into_iter()
            .find_map(|path| String::from_utf8(fleetd_infra::fs::read_regular(path.as_ref()).ok()?).ok())
            .map_or_else(String::new, |raw| short_label(&raw))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let raw = std::process::Command::new("/bin/hostname")
            .output()
            .or_else(|_| std::process::Command::new("hostname").output())
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()));
        raw.map_or_else(String::new, |raw| short_label(&raw))
    }
}

fn short_label(raw: &str) -> String {
    let first = raw.trim().split('.').next().unwrap_or("");
    let label: String = first
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    label.trim_matches('-').to_owned()
}

/// Expand a name template's `{hostname}` with `hostname` (made one DNS label, `host` when nothing is left), trimmed
/// and lowercased. An empty template stays empty: that name is off.
pub fn expand_name(template: &str, hostname: &str) -> String {
    let template = template.trim();
    if template.is_empty() {
        return String::new();
    }
    let mut label = short_label(hostname);
    if label.is_empty() {
        label = "host".to_owned();
    }
    template.replace("{hostname}", &label).to_ascii_lowercase()
}

/// Refuse a name that is not a DNS name ending in `suffix` (labels of 1-63 letters, digits or hyphens, no hyphen at
/// either end, 253 characters at most). `setting` names the key in the refusal.
pub fn validate_name(setting: &str, name: &str, suffix: &str) -> Result<(), String> {
    let bad = || format!("{setting} {name:?} is not a DNS name ending in {suffix}");
    let Some(stem) = name.strip_suffix(suffix) else {
        return Err(bad());
    };
    if stem.is_empty() || name.len() > 253 {
        return Err(bad());
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if name.split('.').all(label_ok) {
        Ok(())
    } else {
        Err(bad())
    }
}

/// True when `host_header` is exactly `name` with this listener's `port` spelled (a name is never matched without
/// its port, as the bound-address rule below requires one). An empty `name` matches nothing.
pub fn host_is_name(host_header: &str, name: &str, port: u16) -> bool {
    if name.is_empty() || host_header.trim().starts_with('[') {
        return false;
    }
    matches!(split_host(host_header), Some((got, Some(p))) if p == port && got == name)
}

/// The port a browser leaves out of an `https` address, its Host and its Origin.
const HTTPS_PORT: u16 = 443;

/// The TLS door's address as a browser spells it: `https://NAME:PORT`, and no port on 443.
pub fn https_base(name: &str, port: u16) -> String {
    let name = host_printable(name);
    if port == HTTPS_PORT { format!("https://{name}") } else { format!("https://{name}:{port}") }
}

/// The Host a TLS listener on `port` checks: a Host without a port names 443 there and nowhere else, so on every other
/// port it is still refused by [`host_is_name`] and [`host_allowed`].
pub fn tls_host(host_header: &str, port: u16) -> std::borrow::Cow<'_, str> {
    if port == HTTPS_PORT && matches!(split_host(host_header), Some((_, None))) {
        format!("{}:{HTTPS_PORT}", host_header.trim()).into()
    } else {
        host_header.into()
    }
}

/// True when `host_header` spells `name` as a browser does after opening `https://NAME` on `outside`, the port this
/// machine redirects to the TLS listener (`console.tls_outside_port`; 0: none): no port on 443, that port on any other.
pub fn host_is_outside(host_header: &str, name: &str, outside: u16) -> bool {
    !name.is_empty() && outside != 0
        && https_base(name, outside).strip_prefix("https://").is_some_and(|spelled| spelled.eq_ignore_ascii_case(host_header.trim()))
}

/// True when `name` (a Host's lowercase name) is a loopback spelling or the console's own `host_name`.
pub fn is_local_name(name: &str, host_name: &str) -> bool {
    is_loopback_name(name) || (!host_name.is_empty() && name == host_name)
}

/// True when the request is a browser's top-level navigation (Fetch Metadata `Sec-Fetch-Mode: navigate`), the one
/// kind of request that carries the owner's cookie and so must land on the one canonical name.
pub fn is_navigation(sec_fetch_mode: Option<&str>) -> bool {
    sec_fetch_mode.is_some_and(|m| m.trim().eq_ignore_ascii_case("navigate"))
}

/// True when `ip` is a private LAN address: RFC 1918 IPv4, IPv4 link-local, IPv6 unique-local (`fc00::/7`) or
/// link-local (`fe80::/10`). Loopback, the tailnet's ranges and every public address are not.
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match normalize_ip(ip) {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            !is_tailnet_ip(ip) && ((s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80)
        }
    }
}

/// The LAN address this machine's default route leaves from: a UDP socket connected to a documentation address
/// (RFC 5737; connect sends nothing) names the source address the kernel would use. Refused when there is no route or
/// the address is not a LAN one (`is_lan_ip`), so a public or tailnet address is never published on the LAN.
pub fn lan_address() -> Result<IpAddr, String> {
    let sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| format!("no LAN address: {e}"))?;
    sock.connect((Ipv4Addr::new(192, 0, 2, 1), 9))
        .map_err(|e| format!("no LAN address: no default route ({e})"))?;
    let ip = sock.local_addr().map_err(|e| format!("no LAN address: {e}"))?.ip();
    if is_lan_ip(ip) {
        Ok(normalize_ip(ip))
    } else {
        Err(format!("no LAN address: the default route leaves from {ip}, which is not a private LAN address"))
    }
}

/// One mDNS name this process publishes through avahi (`avahi-publish -a -R NAME ADDRESS`), withdrawn when dropped.
pub struct MdnsName {
    child: std::process::Child,
}

impl MdnsName {
    /// Publish `name` -> `ip` with `program` (avahi-publish). `Err` when the program is absent or will not start:
    /// the name is then not on the LAN, and the caller says so.
    pub fn publish(program: &str, name: &str, ip: IpAddr) -> io::Result<Self> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(["-a", "-R", name, &ip.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        fleetd_infra::nofile::restore_in_child(&mut cmd);
        let child = cmd.spawn()?;
        Ok(Self { child })
    }
}

impl Drop for MdnsName {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn host_allowed(host_header: &str, bound: &str, port: u16) -> bool {
    let Some((name, Some(got_port))) = split_host(host_header) else { return false; };
    if got_port != port { return false; }
    let bound_clean = bound.trim();
    let wildcard = matches!(bound_clean, "" | "0.0.0.0" | "::");
    if is_loopback_name(&name) { wildcard || is_loopback_name(bound_clean) }
    else if wildcard { name.parse::<IpAddr>().is_ok() }
    else { name == strip_brackets(bound_clean).to_ascii_lowercase() }
}

/// Atomic admission counter enforcing `console.max_connections` and SSE stream reservations.
pub struct ConnectionLimiter { open: AtomicUsize, streams: AtomicUsize, waiting: AtomicUsize }
/// RAII guard releasing a connection slot on drop.
pub struct ConnGuard { limiter: Arc<ConnectionLimiter> }
/// RAII guard releasing an SSE stream slot on drop.
pub struct StreamGuard { limiter: Arc<ConnectionLimiter> }
/// RAII count of a connection that waits for its next request.
pub struct WaitGuard { limiter: Arc<ConnectionLimiter> }

impl Drop for ConnGuard { fn drop(&mut self) { self.limiter.open.fetch_sub(1, Ordering::SeqCst); } }
impl Drop for StreamGuard { fn drop(&mut self) { self.limiter.streams.fetch_sub(1, Ordering::SeqCst); } }
impl Drop for WaitGuard { fn drop(&mut self) { self.limiter.waiting.fetch_sub(1, Ordering::SeqCst); } }

fn try_inc(counter: &AtomicUsize, limit: usize) -> bool {
    if counter.fetch_add(1, Ordering::SeqCst) >= limit { counter.fetch_sub(1, Ordering::SeqCst); return false; }
    true
}

impl ConnectionLimiter {
    pub fn new() -> Arc<Self> { Arc::new(Self { open: AtomicUsize::new(0), streams: AtomicUsize::new(0), waiting: AtomicUsize::new(0) }) }
    pub fn try_admit_connection(self: &Arc<Self>, max_connections: usize) -> Option<ConnGuard> {
        try_inc(&self.open, max_connections).then(|| ConnGuard { limiter: Arc::clone(self) })
    }
    pub fn try_admit_stream(self: &Arc<Self>, max_streams: usize) -> Option<StreamGuard> {
        try_inc(&self.streams, max_streams).then(|| StreamGuard { limiter: Arc::clone(self) })
    }
    /// A connection between two requests: it takes no place, only a worker, and only while [`Self::roomy`].
    pub fn wait(self: &Arc<Self>) -> WaitGuard {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        WaitGuard { limiter: Arc::clone(self) }
    }
    /// Whether half the places are free, with those that wait counted as taken.
    pub fn roomy(&self, max_connections: usize) -> bool {
        self.open.load(Ordering::SeqCst) + self.waiting.load(Ordering::SeqCst) <= max_connections / 2
    }
}

/// Running TCP HTTP listener handle with clean shutdown on `stop()` or `Drop`.
pub struct HttpServerHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    listener: Mutex<Option<Arc<TcpListener>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    on_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(all(test, target_os = "linux"))]
    accept_tid_rx: Mutex<Option<std::sync::mpsc::Receiver<u32>>>,
    #[cfg(all(test, target_os = "linux"))]
    worker_tids: Arc<Mutex<BTreeSet<u32>>>,
}

#[cfg(all(test, target_os = "linux"))]
fn current_linux_tid() -> u32 {
    std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|p| p.file_name().and_then(|n| n.to_str()).and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

impl HttpServerHandle {
    pub fn addr(&self) -> SocketAddr { self.addr }
    pub fn stop(&self) {
        if self.stop.swap(true, Ordering::SeqCst) { return; }
        if let Some(cleanup) = lock_unpoison(&self.on_stop).take() { cleanup(); }
        let woke = lock_unpoison(&self.listener)
            .take()
            .is_some_and(|l| shutdown_tcp_listener(&l).is_ok());
        if !woke || cfg!(not(target_os = "linux")) {
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        }
        if let Some(handle) = lock_unpoison(&self.join).take() { let _ = handle.join(); }
    }
}
impl Drop for HttpServerHandle { fn drop(&mut self) { self.stop(); } }

const ACCEPT_ERR_BACKOFF_MIN_MS: u64 = 5;
const ACCEPT_ERR_BACKOFF_MAX_MS: u64 = 50;
const DOOR_MAX_WORKERS: usize = 16;

fn accept_backoff(err: &io::Error, streak: &mut u32) -> Duration {
    if err.kind() == io::ErrorKind::Interrupted { return Duration::ZERO; }
    let shift = (*streak).min(4);
    *streak = streak.saturating_add(1);
    Duration::from_millis(ACCEPT_ERR_BACKOFF_MIN_MS.saturating_mul(1u64 << shift).min(ACCEPT_ERR_BACKOFF_MAX_MS))
}

struct PoolState {
    jobs: VecDeque<(TcpStream, IpAddr)>,
    idle: usize,
    workers: usize,
    spawning: usize,
    active_spawners: usize,
    closed: bool,
    handles: Vec<JoinHandle<()>>,
}

struct WorkerGuard { queue: Arc<(Mutex<PoolState>, Condvar)> }

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut st = lock_unpoison(&self.queue.0);
        st.workers = st.workers.saturating_sub(1);
        self.queue.1.notify_all();
    }
}

/// Serve one TCP listener through a bounded worker pool. The accept loop backs off repeated accept errors instead of
/// busy-spinning; at most `max_workers()` request threads exist, at most twice that many accepted connections (as it
/// was at the start) wait in the queue, and a connection beyond both bounds is handed to `refuse` (which answers it in the listener's own protocol —
/// never a bare close) before the stream drops. A panicking request never takes its worker's slot with it.
///
/// Returns the server handle along with a wake callback that spawns workers for any queued connections when
/// `max_workers()` increases dynamically (e.g. after `/v1/stream` calls `lines.place()`).
fn serve_tcp_pool<F, R>(
    listener: TcpListener,
    accept_name: &'static str,
    worker_name: &'static str,
    max_workers: impl Fn() -> usize + Send + Sync + 'static,
    timeout: Duration,
    handle_conn: F,
    refuse: R,
) -> io::Result<(HttpServerHandle, Arc<dyn Fn() + Send + Sync>)>
where
    F: Fn(TcpStream, IpAddr, &AtomicBool, u16) + Send + Sync + 'static,
    R: Fn(&mut TcpStream, IpAddr) + Send + 'static,
{
    let (addr, stop) = (listener.local_addr()?, Arc::new(AtomicBool::new(false)));
    let listener = Arc::new(listener);
    let accept_listener = Arc::clone(&listener);
    let serving_port = addr.port();
    let stop_flag = Arc::clone(&stop);
    #[cfg(all(test, target_os = "linux"))]
    let (accept_tid_tx, accept_tid_rx) = std::sync::mpsc::sync_channel(1);
    #[cfg(all(test, target_os = "linux"))]
    let worker_tids = Arc::new(Mutex::new(BTreeSet::new()));
    #[cfg(all(test, target_os = "linux"))]
    let worker_tids_bg = Arc::clone(&worker_tids);
    let max_workers = Arc::new(max_workers);
    let max_queued = max_workers().saturating_mul(2).max(16);
    let queue = Arc::new((Mutex::new(PoolState { jobs: VecDeque::new(), idle: 0, workers: 0, spawning: 0, active_spawners: 0, closed: false, handles: Vec::new() }), Condvar::new()));
    let handle_conn = Arc::new(handle_conn);

    // Spawn workers for queued connections up to the current `max_workers()` budget.
    // Call `max_workers()` OUTSIDE `queue.0` so `lines.open` is never locked while holding `queue.0`.
    let spawn_needed: Arc<dyn Fn() + Send + Sync> = {
        let queue = Arc::clone(&queue);
        let handle_conn = Arc::clone(&handle_conn);
        let stop_flag = Arc::clone(&stop_flag);
        let max_workers = Arc::clone(&max_workers);
        #[cfg(all(test, target_os = "linux"))]
        let worker_tids_bg = Arc::clone(&worker_tids_bg);
        Arc::new(move || {
            let cap = max_workers().max(1);
            let to_spawn = {
                let mut st = lock_unpoison(&queue.0);
                if st.closed { return; }
                let mut n = 0usize;
                // An idle worker that was just told to wake still counts as idle, and in-flight
                // spawns are already on their way to pop jobs, so weigh the queue against both.
                while st.jobs.len() > st.idle.saturating_add(st.spawning) && st.workers < cap {
                    st.workers += 1;
                    st.spawning += 1;
                    n += 1;
                }
                if n > 0 {
                    st.active_spawners += 1;
                }
                if n > 0 || !st.jobs.is_empty() {
                    queue.1.notify_all();
                }
                n
            };
            if to_spawn == 0 { return; }
            let mut spawned = Vec::with_capacity(to_spawn);
            let mut failed = 0usize;
            for _ in 0..to_spawn {
                let (q, handler, closing) = (Arc::clone(&queue), Arc::clone(&handle_conn), Arc::clone(&stop_flag));
                #[cfg(all(test, target_os = "linux"))]
                let wtids = Arc::clone(&worker_tids_bg);
                match thread::Builder::new().name(worker_name.into()).spawn(move || {
                    #[cfg(all(test, target_os = "linux"))]
                    {
                        let tid = current_linux_tid();
                        if tid != 0 {
                            lock_unpoison(&wtids).insert(tid);
                        }
                    }
                    let _guard = WorkerGuard { queue: Arc::clone(&q) };
                    let mut first_entry = true;
                    loop {
                        let job = {
                            let mut st = lock_unpoison(&q.0);
                            if first_entry {
                                st.spawning = st.spawning.saturating_sub(1);
                                first_entry = false;
                            }
                            loop {
                                if let Some(item) = st.jobs.pop_front() { break Some(item); }
                                if st.closed { break None; }
                                st.idle += 1;
                                st = q.1.wait(st).unwrap_or_else(|p| p.into_inner());
                                st.idle = st.idle.saturating_sub(1);
                            }
                        };
                        let Some((s, ip)) = job else { break; };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold(worker_name, || handler(s, ip, &closing, serving_port))));
                    }
                }) {
                    Ok(wh) => spawned.push(wh),
                    Err(_) => failed += 1,
                }
            }
            let mut st = lock_unpoison(&queue.0);
            st.workers = st.workers.saturating_sub(failed);
            st.spawning = st.spawning.saturating_sub(failed);
            st.handles.extend(spawned);
            st.active_spawners = st.active_spawners.saturating_sub(1);
            if st.closed {
                queue.1.notify_all();
            }
        })
    };

    let accept_spawn = Arc::clone(&spawn_needed);
    let handle = thread::Builder::new().name(accept_name.into()).spawn(move || {
        #[cfg(all(test, target_os = "linux"))]
        let _ = accept_tid_tx.send(current_linux_tid());
        let mut err_streak = 0u32;
        let mut last_emfile_log: Option<std::time::Instant> = None;
        loop {
            if stop_flag.load(Ordering::SeqCst) { break; }
            let (mut stream, peer) = match accept_listener.accept() {
                Ok((stream, peer)) => { err_streak = 0; last_emfile_log = None; (stream, peer) }
                Err(err) => {
                    if stop_flag.load(Ordering::SeqCst) { break; }
                    if fleetd_infra::nofile::is_fd_exhausted(&err)
                        && last_emfile_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                    {
                        eprintln!("{}", fleetd_infra::nofile::format_accept_emfile(accept_name, &err));
                        last_emfile_log = Some(std::time::Instant::now());
                    }
                    let delay = accept_backoff(&err, &mut err_streak);
                    if !delay.is_zero() { thread::sleep(delay); }
                    continue;
                }
            };
            if stop_flag.load(Ordering::SeqCst) { break; }
            let _ = stream.set_read_timeout(Some(timeout));
            let _ = stream.set_write_timeout(Some(timeout));
            let queued = {
                let mut st = lock_unpoison(&queue.0);
                if st.jobs.len() >= max_queued {
                    drop(st);
                    refuse(&mut stream, peer.ip());
                    false
                } else {
                    st.jobs.push_back((stream, peer.ip()));
                    queue.1.notify_one();
                    true
                }
            };
            if queued {
                accept_spawn();
            }
        }
        let _ = shutdown_tcp_listener(&accept_listener);
        drop(accept_listener);
        let workers = {
            let mut st = lock_unpoison(&queue.0);
            st.closed = true;
            st.jobs.clear();
            queue.1.notify_all();
            while st.active_spawners > 0 {
                st = queue.1.wait(st).unwrap_or_else(|p| p.into_inner());
            }
            std::mem::take(&mut st.handles)
        };
        for wh in workers { let _ = wh.join(); }
    })?;
    Ok((HttpServerHandle {
        addr,
        stop,
        listener: Mutex::new(Some(listener)),
        join: Mutex::new(Some(handle)),
        on_stop: Mutex::new(None),
        #[cfg(all(test, target_os = "linux"))]
        accept_tid_rx: Mutex::new(Some(accept_tid_rx)),
        #[cfg(all(test, target_os = "linux"))]
        worker_tids,
    }, spawn_needed))
}

struct VoiceStops(Arc<Console>);

impl Drop for VoiceStops { fn drop(&mut self) { self.0.voice_stops(); } }

/// How many workers a listener may have now: those of the pages, and one more for each line open under `/v1/`.
fn workers(console: &Arc<Console>) -> impl Fn() -> usize + Send + Sync + 'static {
    let console = Arc::clone(console);
    move || console.settings().max_connections.saturating_add(4).saturating_add(console.lines_open())
}

fn attach_line_waker(handle: HttpServerHandle, console: &Arc<Console>, wake: Arc<dyn Fn() + Send + Sync>) -> HttpServerHandle {
    let waker_id = console.register_line_waker(wake);
    let console = Arc::clone(console);
    *lock_unpoison(&handle.on_stop) = Some(Box::new(move || console.unregister_line_waker(waker_id)));
    handle
}

/// Start serving `console` on an already-bound `TcpListener` (so port 0 can be resolved before
/// constructing `Console`). Stops cleanly when the returned handle is stopped or dropped.
pub fn start_console_http(listener: TcpListener, console: Arc<Console>, kind: ListenerKind) -> io::Result<HttpServerHandle> {
    let (timeout, max_workers) = (console.settings().request_timeout(), workers(&console));
    console.bind_calls();
    if kind == ListenerKind::Loopback {
        // A new front comes with every version: what the settings no longer keep goes with it.
        console.sweep_voice_recordings();
        console.warm_on_start();
    }
    let metrics = Arc::clone(console.metrics());
    // It goes with the last worker, before the handle's `stop` returns: the process may end without dropping the console.
    let voice = (kind == ListenerKind::Loopback).then(|| VoiceStops(Arc::clone(&console)));
    let reg_console = Arc::clone(&console);
    let (handle, wake) = serve_tcp_pool(listener, "fleetd-console-http", "fleetd-console-req", max_workers, timeout,
        move |mut s, _ip, closing, serving_port| { let _ = &voice; if let Ok(peer) = s.peer_addr() { let _ = console.serve_peer(&mut s, None, peer, kind, closing, serving_port); } },
        move |s, _ip| {
            metrics.note_listener_refusal();
            let _ = write_http_response(s, HttpResponse::plain(503, "too many connections waiting; retry shortly"), false);
        })?;
    Ok(attach_line_waker(handle, &reg_console, wake))
}

/// Start serving `console` on an already-bound `TcpListener`, wrapping every accepted stream in the
/// TLS transport (`crate::tls`) BEFORE the console's HTTP dispatch: same bounds, same peer identity,
/// same refusal answer, and no plaintext path on this listener. The caller starts it only on the
/// tailnet door and only when `console.tls` is on (fail closed: a handshake failure ends the
/// connection, never a downgrade).
pub fn start_console_tls_http(
    listener: TcpListener,
    console: Arc<Console>,
    kind: ListenerKind,
    config: Arc<rustls::server::ServerConfig>,
) -> io::Result<HttpServerHandle> {
    let (timeout, max_workers) = (console.settings().request_timeout(), workers(&console));
    let metrics = Arc::clone(console.metrics());
    let reg_console = Arc::clone(&console);
    let (handle, wake) = serve_tcp_pool(listener, "fleetd-console-tls", "fleetd-console-tls-req", max_workers, timeout,
        move |s, _ip, closing, serving_port| {
            // The wrap is the whole point: a peer that does not complete the handshake never reaches
            // serve_peer, and its connection ends (fail closed). The peer identity serve_peer sees is
            // the TCP peer the accept loop read, unchanged.
            let peer = match s.peer_addr() {
                Ok(peer) => peer,
                Err(_) => return,
            };
            // The end of an answer goes at once: nothing after it pushes it out on a connection that stays open.
            let _ = s.set_nodelay(true);
            let Ok(mut tls) = crate::tls::wrap_server(s, Arc::clone(&config)) else {
                return;
            };
            let _ = console.serve_in_turn(&mut tls, peer, kind, closing, serving_port);
            // A TLS session ends with close_notify, not a bare TCP close: rustls does not send it on
            // drop, so without this the peer's read ends in UnexpectedEof instead of a clean EOF.
            tls.send_close_notify();
        },
        move |s, _ip| {
            metrics.note_listener_refusal();
            let _ = write_http_response(s, HttpResponse::plain(503, "too many connections waiting; retry shortly"), false);
        })?;
    Ok(attach_line_waker(handle, &reg_console, wake))
}

/// Start serving `door` on an already-bound `TcpListener`. Stops cleanly when the returned handle
/// is stopped or dropped.
pub fn start_door_http(listener: TcpListener, door: Arc<OwnerDoor>) -> io::Result<HttpServerHandle> {
    let timeout = Duration::from_secs(door.settings().read_timeout_s.max(1));
    let (handle, _) = serve_tcp_pool(listener, "fleetd-door-http", "fleetd-door-req", || DOOR_MAX_WORKERS, timeout,
        move |mut s, ip, _, _| { let _ = door.handle_stream(&mut s, ip); },
        move |s, _ip| {
            let _ = write_http_response(s, HttpResponse::plain(503, "owner door busy: too many connections waiting; retry shortly"), true);
        })?;
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::door::{BackendOutcome, OwnerDoorBackend};
    use crate::http::{DomainWrite, OwnerAuthority, WriteError, WriteOutcome};
    use crate::settings::{ConsoleSettings, OwnerDoorSettings};
    use serde_json::Value;
    use std::io::Read;
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;

    static SERIAL: StdMutex<()> = StdMutex::new(());

    /// A read for a test that counts answers: a signal's Interrupted is retried, never counted as
    /// "no answer" (a silent skip would read as a flaky 503 count of zero).
    fn read_retrying(s: &mut TcpStream, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match s.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    struct NoAuth;
    impl OwnerAuthority for NoAuth {
        fn valid_owner_session(&self, _token: &str) -> bool { false }
    }

    struct NoWrite;
    impl DomainWrite for NoWrite {
        fn write(&self, _path: &str, _payload: Value) -> Result<WriteOutcome, WriteError> { Err(WriteError::unknown("test")) }
    }

    struct NoDoorBackend;
    impl OwnerDoorBackend for NoDoorBackend {
        fn read_api(&self, _path: &str, _param: &str) -> Result<Value, (u16, String)> { Ok(Value::Null) }
        fn write_api(&self, _path: &str, _payload: Value) -> BackendOutcome { BackendOutcome::Unknown("test".into()) }
    }

    #[cfg(target_os = "linux")]
    fn wait_accept_tid(srv: &HttpServerHandle) -> u32 {
        let rx = lock_unpoison(&srv.accept_tid_rx).take().expect("accept_tid_rx");
        let tid = rx.recv().expect("accept thread sent its Linux TID");
        assert_ne!(tid, 0, "accept thread must report a non-zero Linux TID");
        tid
    }

    #[cfg(target_os = "linux")]
    fn count_live_worker_tids(srv: &HttpServerHandle, comm_name: &str) -> usize {
        let tids: Vec<u32> = lock_unpoison(&srv.worker_tids).iter().copied().collect();
        tids.into_iter()
            .filter(|tid| {
                std::fs::read_to_string(format!("/proc/self/task/{tid}/comm"))
                    .is_ok_and(|c| c.trim() == comm_name)
            })
            .count()
    }

    // Missing schedstat readings are not evidence of an idle accept thread.
    #[cfg(target_os = "linux")]
    #[test]
    fn accept_error_loops_do_not_busy_spin_on_console_and_door() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("g5-listen-spin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let settings = ConsoleSettings { port, warm_on_start: false, request_timeout_s: 1.0, ..Default::default() };
        let console = Arc::new(Console::try_new(PathBuf::from(&dir), settings, Some("tok".into()), Arc::new(NoAuth), Arc::new(NoWrite)).unwrap());
        let console_srv = start_console_http(listener, console, ListenerKind::Loopback).unwrap();
        let console_tid = wait_accept_tid(&console_srv);
        thread::sleep(Duration::from_millis(50));
        let c0 = fleetd_infra::proc::task_cpu(console_tid).expect("read console accept thread CPU");
        thread::sleep(Duration::from_millis(300));
        let c1 = fleetd_infra::proc::task_cpu(console_tid).expect("read console accept thread CPU");
        console_srv.stop();
        let console_cpu = c1.saturating_sub(c0);

        let door_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let door_port = door_listener.local_addr().unwrap().port();
        door_listener.set_nonblocking(true).unwrap();
        let door = Arc::new(OwnerDoor::new_unpublished(OwnerDoorSettings { port: door_port, read_timeout_s: 1, ..Default::default() }, Arc::new(NoDoorBackend)).unwrap());
        let door_srv = start_door_http(door_listener, door).unwrap();
        let door_tid = wait_accept_tid(&door_srv);
        thread::sleep(Duration::from_millis(50));
        let d0 = fleetd_infra::proc::task_cpu(door_tid).expect("read door accept thread CPU");
        thread::sleep(Duration::from_millis(300));
        let d1 = fleetd_infra::proc::task_cpu(door_tid).expect("read door accept thread CPU");
        door_srv.stop();
        let door_cpu = d1.saturating_sub(d0);

        let _ = std::fs::remove_dir_all(&dir);
        assert!(console_cpu < Duration::from_millis(50), "console accept loop busy-spun on accept errors: {console_cpu:?} CPU in 300ms wall");
        assert!(door_cpu < Duration::from_millis(50), "door accept loop busy-spun on accept errors: {door_cpu:?} CPU in 300ms wall");
    }

    // Counts only THIS door server's live worker TIDs via Linux `/proc/self/task/<tid>/comm`; off
    // Linux the reader would return 0 and assert vacuously.
    #[cfg(target_os = "linux")]
    #[test]
    fn start_door_http_caps_concurrent_request_threads() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let door = Arc::new(OwnerDoor::new_unpublished(OwnerDoorSettings { port, read_timeout_s: 3, ..Default::default() }, Arc::new(NoDoorBackend)).unwrap());
        let srv = start_door_http(listener, door).unwrap();
        assert_eq!(DOOR_MAX_WORKERS, 16, "owner door worker budget");
        // One more than the workers plus the two-worker-width queue. Any dial
        // can be refused: a late worker can free a queue slot before the last dial.
        let conns: Vec<_> = (0..=3 * DOOR_MAX_WORKERS).map(|_| {
            let s = TcpStream::connect(srv.addr()).unwrap();
            s.set_nonblocking(true).unwrap();
            s
        }).collect();
        let refused = || conns.iter().rev().any(|s| {
            let mut status = [0; 12];
            matches!(s.peek(&mut status), Ok(12)) && &status == b"HTTP/1.1 503"
        });
        crate::testwait::until("every worker is up and an overflow connection has its 503", || {
            lock_unpoison(&srv.worker_tids).len() >= DOOR_MAX_WORKERS && refused()
        });
        let live = count_live_worker_tids(&srv, "fleetd-door-req");
        drop(conns);
        srv.stop();
        assert_eq!(live, DOOR_MAX_WORKERS, "live door workers under saturation");
        // stop joins even a surplus worker that had not registered at sampling time.
        assert_eq!(lock_unpoison(&srv.worker_tids).len(), DOOR_MAX_WORKERS);
    }

    #[test]
    fn listener_queue_overflow_answers_503_and_counts_the_refusal() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("g5-listen-503-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = ConsoleSettings { port, max_connections: 1, request_timeout_s: 3.0, warm_on_start: false, ..Default::default() };
        let console = Arc::new(Console::try_new(PathBuf::from(&dir), settings, Some("tok".into()), Arc::new(NoAuth), Arc::new(NoWrite)).unwrap());
        let metrics = Arc::clone(console.metrics());
        let srv = start_console_http(listener, console, ListenerKind::Loopback).unwrap();
        let before = metrics.listener_refusals();
        // 5 workers + a 16-connection queue: connections 22..40 of 40 silent dials are refused.
        let mut conns = Vec::with_capacity(40);
        for _ in 0..40 {
            let s = TcpStream::connect(srv.addr()).unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
            conns.push(s);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while metrics.listener_refusals() == before && std::time::Instant::now() < deadline {
            thread::park_timeout(Duration::from_millis(10));
        }
        let mut refused = 0usize;
        let mut buf = [0u8; 64];
        while refused == 0 && std::time::Instant::now() < deadline {
            for s in conns.iter_mut().rev() {
                if let Ok(n) = read_retrying(s, &mut buf) {
                    if n > 0 && buf[..n].starts_with(b"HTTP/1.1 503") { refused += 1; }
                }
            }
            if refused == 0 { thread::park_timeout(Duration::from_millis(10)); }
        }
        drop(conns);
        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused > 0, "a connection past the bounded queue must be answered 503, not closed silently (0 of 40)");
        assert!(metrics.listener_refusals() >= before + refused as u64,
            "every 503 refusal must count on the health page's metrics (before {before}, refused {refused}, now {})",
            metrics.listener_refusals());
    }

    #[test]
    fn door_listener_queue_overflow_answers_503() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let door = Arc::new(OwnerDoor::new_unpublished(OwnerDoorSettings { port, read_timeout_s: 3, ..Default::default() }, Arc::new(NoDoorBackend)).unwrap());
        let srv = start_door_http(listener, door).unwrap();
        // 16 workers + a 32-connection queue: connections 49..60 of 60 silent dials are refused.
        let mut conns = Vec::with_capacity(60);
        for _ in 0..60 {
            let s = TcpStream::connect(srv.addr()).unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
            conns.push(s);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut refused = 0usize;
        let mut buf = [0u8; 64];
        while refused == 0 && std::time::Instant::now() < deadline {
            for s in conns.iter_mut().rev() {
                if let Ok(n) = read_retrying(s, &mut buf) {
                    if n > 0 && buf[..n].starts_with(b"HTTP/1.1 503") { refused += 1; }
                }
            }
            if refused == 0 { thread::park_timeout(Duration::from_millis(10)); }
        }
        drop(conns);
        srv.stop();
        assert!(refused > 0, "a door connection past the bounded queue must be answered 503, not closed silently (0 of 60)");
    }

    #[test]
    fn start_console_http_bounds_queued_connections_when_workers_saturated() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("g5-listen-qcap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = ConsoleSettings { port, max_connections: 1, request_timeout_s: 3.0, warm_on_start: false, ..Default::default() };
        let console = Arc::new(Console::try_new(PathBuf::from(&dir), settings, Some("tok".into()), Arc::new(NoAuth), Arc::new(NoWrite)).unwrap());
        let srv = start_console_http(listener, console, ListenerKind::Loopback).unwrap();
        let mut conns = Vec::with_capacity(40);
        for _ in 0..40 {
            let s = TcpStream::connect(srv.addr()).unwrap();
            let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
            conns.push(s);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut closed = 0usize;
        let mut buf = [0u8; 64];
        while closed == 0 && std::time::Instant::now() < deadline {
            for s in conns.iter_mut().rev() {
                match read_retrying(s, &mut buf) {
                    Ok(n) if n > 0 && buf[..n].starts_with(b"HTTP/1.1 503") => closed += 1,
                    Ok(0) => closed += 1,
                    Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe) => closed += 1,
                    _ => {}
                }
            }
            if closed == 0 { thread::park_timeout(Duration::from_millis(10)); }
        }
        drop(conns);
        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(closed > 0, "start_console_http hoarded all 40 saturated connections in an unbounded queue (0 closed or refused)");
    }

    /// Two connections came while one worker was idle.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_connections_at_once_do_not_wait_for_each_other() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for round in 0..100 {
            let (began, seen) = std::sync::mpsc::channel();
            let (srv, _) = serve_tcp_pool(TcpListener::bind("127.0.0.1:0").unwrap(), "two-accept", "two-req", || 8, Duration::from_secs(9),
                move |mut s, _, _, _| { let _ = began.send(()); let _ = s.read(&mut [0; 1]); }, |_, _| {}).unwrap();
            let dial = || TcpStream::connect(srv.addr()).unwrap();
            drop(dial());
            seen.recv().unwrap();
            crate::testwait::until("the first worker sleeps: it has nothing to read, so it is idle", || {
                lock_unpoison(&srv.worker_tids).iter().any(|t| std::fs::read_to_string(format!("/proc/self/task/{t}/stat")).is_ok_and(|s| s.contains(") S ")))
            });
            let both = (dial(), dial());
            for _ in 0..2 { seen.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| panic!("round {round}: one waits for the other's end")); }
            drop(both);
        }
    }

    #[test]
    fn machine_short_hostname_and_darwin_local_label_match_install_url_contract() {
        let host = machine_short_hostname();
        assert!(!host.is_empty(), "machine_short_hostname must return a non-empty DNS label");
        let expanded = expand_name(DEFAULT_HOST_NAME, &host);
        assert_eq!(expanded, format!("fleet-{host}.localhost"));
        assert_eq!(validate_name("console.host_name", &expanded, HOST_NAME_SUFFIX), Ok(()));

        assert_eq!(short_label("Dev-MacBook.example\n"), "dev-macbook");
        assert_eq!(
            expand_name(DEFAULT_HOST_NAME, "Dev-MacBook.example\n"),
            "fleet-dev-macbook.localhost"
        );
    }

    /// Regression for `front_keeps_tls_after_setup_and_releases_it_in_stop_web` (`ConnectionReset`
    /// under parallel load in `job_3df7ff4b43d8c23ce6f48b7b`): if a concurrent `fork()` child still
    /// holds a `SOCK_CLOEXEC` duplicate of the listening descriptor until `execve()`, `close()` alone
    /// leaves the socket in `TCP_LISTEN`, so a dial after `stop()` enters the accept queue and fails
    /// with `ConnectionReset` when the child execs instead of receiving `ConnectionRefused`.
    #[cfg(target_os = "linux")]
    #[test]
    fn stop_shuts_down_tcp_listener_even_with_inherited_fd() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _inherited = listener.try_clone().unwrap();
        let door = Arc::new(
            OwnerDoor::new_unpublished(
                OwnerDoorSettings { port: addr.port(), read_timeout_s: 1, ..Default::default() },
                Arc::new(NoDoorBackend),
            )
            .unwrap(),
        );
        let srv = start_door_http(listener, door).unwrap();
        srv.stop();
        let err = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
            .expect_err("stop must transition listener out of TCP_LISTEN even while an inherited fd is open");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
        let rebound = TcpListener::bind(addr).expect("stopped listener port must be immediately rebindable");
        drop(rebound);
    }
}
