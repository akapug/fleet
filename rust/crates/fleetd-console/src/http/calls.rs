//! The line his phone calls in on: a listener that is open only while a program for calls is named and a Call window stands,
//! that asks who a connection is before anything else, and one child a call, which gets the connection and a key of its own.
//! The console reads and writes nothing on a call's connection.
use super::window::{now, Door};
use super::*;
use fleetd_infra::phoneline::{listen_on_device, readable, start_child};
use fleetd_infra::proc::signal_group;
use fleetd_infra::time::UtcTimestamp;
use serde_json::json;
use std::fs::{File, OpenOptions};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::process::Child;

/// The network device of the tailnet on this machine.
const TAILNET_DEVICE: &str = "tailscale0";
/// Connections that wait while the phone's is looked up; the system turns away the rest. As many are taken at one wake.
const WAITING: i32 = 64;
const MOST_S: u64 = 7200;
/// How long a child has to hang up once told.
const HANG_UP: Duration = Duration::from_secs(2);
/// Over this many bytes the log of the calls is set aside before the next one.
const LOG_MOST: u64 = 256 * 1024;
/// How often the window is looked at, unasked, with a call up and with none.
const LOOK_CALL: Duration = Duration::from_secs(5);
const LOOK_IDLE: Duration = Duration::from_secs(30);
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// What the Voice page is told of the line.
#[derive(Clone, Default)]
pub(super) struct Told {
    /// Why no call can come in although the window stands.
    down: bool,
    /// The port that listens now.
    pub(super) open: Option<u16>,
    pub(super) up_since: Option<u64>,
    /// When the last call began and how many seconds it lasted.
    last: Option<(u64, u64)>,
    /// Connections of other devices, closed without a word.
    pub(super) refused: u64,
}

#[derive(Default)]
pub(super) struct Calls {
    bell: Mutex<Option<UnixStream>>,
    told: Mutex<Told>,
    hang_up: AtomicBool,
    stop: AtomicBool,
}

impl Calls {
    /// The window changed: the line looks at it now.
    pub(super) fn ring(&self) {
        if let Some(bell) = &*self.bell.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = (&*bell).write(&[1]);
        }
    }

    /// The call that is up is to end; the window stands. With none up this does nothing.
    pub(super) fn end(&self) {
        self.hang_up.store(true, Ordering::SeqCst);
        self.ring();
    }

    pub(super) fn told(&self) -> Told { self.told.lock().unwrap_or_else(|e| e.into_inner()).clone() }

    fn tell(&self, change: impl FnOnce(&mut Told)) { change(&mut self.told.lock().unwrap_or_else(|e| e.into_inner())) }
}

/// The line, for as long as it is held. Dropped: the call that is up is over and the port is free.
pub struct CallLine {
    calls: Arc<Calls>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CallLine {
    fn drop(&mut self) {
        self.calls.stop.store(true, Ordering::SeqCst);
        self.calls.ring();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Call {
    child: Child,
    line: TcpStream,
    window: String,
    began: Instant,
    at: u64,
    log: Option<File>,
}

fn note_in(log: Option<&mut File>, what: &str) {
    if let (Some(log), Some(time)) = (log, UtcTimestamp::now()) {
        let _ = writeln!(log, "{} console: {what}", time.format_utc_seconds());
    }
}

struct Line {
    door: Door,
    chat: std::sync::Weak<ChatPage>,
    calls: Arc<Calls>,
    program: Vec<String>,
    device: &'static str,
    at: SocketAddr,
    home: PathBuf,
    page_token: String,
    port: u16,
    bell: UnixStream,
    /// The address of the phone the window stands for, as the last look found it. No other is looked up.
    phone: Option<IpAddr>,
    call: Option<Call>,
}

impl Console {
    /// Open the line for calls, once the console answers on its own address. None: no program for calls is named (as shipped),
    /// or no device of his can be told from another here.
    pub fn start_calls(&self) -> Option<CallLine> {
        self.start_calls_on(TAILNET_DEVICE, self.tailnet.as_ref()?.bind_ip)
    }

    pub(super) fn start_calls_on(&self, device: &'static str, ip: IpAddr) -> Option<CallLine> {
        if self.settings.call_program.is_empty() || !self.windows_enabled() {
            return None;
        }
        let (ours, theirs) = UnixStream::pair().ok()?;
        ours.set_nonblocking(true).ok()?;
        theirs.set_nonblocking(true).ok()?;
        let line = Line {
            door: self.door()?,
            chat: Arc::downgrade(self.chat.as_ref()?),
            calls: Arc::clone(&self.calls),
            program: self.settings.call_program.clone(),
            device,
            at: SocketAddr::new(ip, self.settings.call_port),
            home: self.state_root.join("run/call-home"),
            page_token: self.write_token.clone(),
            port: self.settings.port,
            bell: theirs,
            phone: None,
            call: None,
        };
        *self.calls.bell.lock().unwrap_or_else(|e| e.into_inner()) = Some(ours);
        // The child is killed with the thread that started it, so this one thread starts, ends and outlives every child.
        let thread = std::thread::Builder::new().name("fleetd-calls".into()).spawn(move || line.run()).ok()?;
        Some(CallLine { calls: Arc::clone(&self.calls), thread: Some(thread) })
    }

    /// What the Voice page draws of it, for the signed-in device `device`. The address is for the phone that may call alone.
    pub(super) fn calls_state(&self, device: &OwnerDevice, addr: SocketAddr, time: u64) -> io::Result<Value> {
        if self.settings.call_program.is_empty() {
            return Ok(json!({"state": "none"}));
        }
        let Some(window) = self.windows.call(time)? else {
            return Ok(json!({"state": "off", "phone": self.is_phone(addr, device)}));
        };
        if window.binding != device.binding {
            return Ok(json!({"state": "other", "device": window.device, "up_since": self.calls.told().up_since}));
        }
        let told = self.calls.told();
        let ip = self.tailnet.as_ref().map(|t| t.bind_ip.to_string()).unwrap_or_default();
        Ok(json!({
            "state": "on", "until": window.until, "down": told.down, "up_since": told.up_since,
            "address": format!("sip:fleet@{ip}:{};transport=tcp", self.settings.call_port),
            "last": told.last.map(|(at, s)| json!({"at": at, "seconds": s})),
        }))
    }
}

impl Line {
    fn run(mut self) {
        let mut listener: Option<TcpListener> = None;
        let mut looked: Option<Instant> = None;
        self.end_key();
        while !self.calls.stop.load(Ordering::SeqCst) {
            let every = if self.call.is_some() { LOOK_CALL } else { LOOK_IDLE };
            if looked.is_none_or(|at| at.elapsed() >= every) {
                let read = self.look(&mut listener);
                looked = (read || self.call.is_some()).then(Instant::now);
            }
            if self.calls.hang_up.swap(false, Ordering::SeqCst) {
                self.end_call();
            }
            self.watch_call();
            let wait = match (&self.call, looked) {
                (Some(_), _) => Duration::from_millis(200),
                // The record did not read, so what he pressed is not known yet.
                (None, None) => LOOK_AGAIN,
                (None, Some(_)) => every,
            };
            let mut files = vec![self.bell.as_fd()];
            files.extend(listener.as_ref().map(|l| l.as_fd()));
            let Ok(ready) = readable(&files, wait) else { break };
            if ready[0] {
                while matches!((&self.bell).read(&mut [0; 64]), Ok(n) if n > 0) {}
                looked = None;
                continue;
            }
            if let Some(listener) = listener.as_ref().filter(|_| ready.get(1) == Some(&true)) {
                self.answer(listener);
            }
        }
        self.end_call();
    }

    /// Take what waits, up to the phone's own call. Any other address is closed at once and unasked, so that no other device
    /// keeps the phone out or this console's look-ups busy.
    fn answer(&mut self, listener: &TcpListener) {
        for _ in 0..WAITING {
            let Ok((line, peer)) = listener.accept() else { return };
            let peer = SocketAddr::new(normalize_ip(peer.ip()), peer.port());
            if self.phone == Some(peer.ip()) {
                return self.take(line, peer);
            }
            self.calls.tell(|t| t.refused += 1);
        }
    }

    /// Open or close the listener as the window stands, and end a call whose window is over. False: the record did not read.
    fn look(&mut self, listener: &mut Option<TcpListener>) -> bool {
        let Some(time) = now() else { return false };
        if self.call.is_some() {
            // It asks after the phone too, and ends a window whose phone is no longer his.
            let _ = self.door.stands(|now| self.door.windows.call(now));
        }
        match self.door.windows.call(time) {
            Ok(Some(window)) => {
                self.phone = Some(normalize_ip(window.peer.ip()));
                if self.call.as_ref().is_some_and(|c| c.window != window.id) {
                    self.end_call();
                }
                if listener.is_none() {
                    *listener = listen_on_device(self.device, self.at, WAITING).ok();
                }
                let open = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|at| at.port());
                self.calls.tell(|t| (t.down, t.open) = (open.is_none(), open));
            }
            Ok(None) => {
                (*listener, self.phone) = (None, None);
                self.end_call();
                self.calls.tell(|t| (t.down, t.open) = (false, None));
            }
            // The record does not read just now. The child's key is asked anew at each use, so it does nothing meanwhile.
            Err(_) => return false,
        }
        true
    }

    /// A connection came in from the phone's address. Unless it is that one phone, it is closed without a byte.
    fn take(&mut self, line: TcpStream, peer: SocketAddr) {
        let door = &self.door;
        let his = door.fills.upgrade().and_then(|fills| device::look_up(&door.lookup, &fills, door.timeout, peer));
        let standing = match his {
            Some(DeviceMatch::Verified(device)) => door.stands(|now| Ok(door.windows.call(now)?.filter(|w| w.binding == device.binding))),
            _ => None,
        };
        let Some(window) = standing else { return self.calls.tell(|t| t.refused += 1) };
        let Some(front) = self.chat.upgrade().and_then(|chat| chat.front_seat()) else { return };
        // The call before goes first, while its key still tells the console that it is over.
        self.end_call();
        let _ = self.start(line, peer, window.id, &front);
    }

    fn start(&mut self, line: TcpStream, peer: SocketAddr, window: String, front: &str) -> io::Result<()> {
        let at = now().ok_or(io::ErrorKind::Other)?;
        let key = self.door.windows.rekey_call(&window, at)?;
        match std::fs::remove_dir_all(&self.home) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => fleetd_infra::fs::create_private_dirs(&self.home)?,
        }
        line.set_nonblocking(false)?;
        let (note, mut words) = io::pipe()?;
        let said = json!({
            "v": 1, "key": key, "base": format!("http://127.0.0.1:{}", self.port), "page_token": self.page_token,
            "lane": format!("/chat/{}", fleetd_chat::store::dm_room(front)), "front": front,
            "peer": peer.to_string(), "media_ip": self.at.ip().to_string(), "most_s": MOST_S,
        });
        // Far less than a pipe holds, so this waits for nobody; closed right after, so the child sees the end.
        writeln!(words, "{said}")?;
        drop(words);
        let mut log = self.open_log().ok();
        note_in(log.as_mut(), "a call begins");
        let kept = log.as_ref().and_then(|log| log.try_clone().ok());
        let child = start_child(&self.program, &self.home, OwnedFd::from(line.try_clone()?), OwnedFd::from(note), kept)?;
        self.call = Some(Call { child, line, window, began: Instant::now(), at, log });
        self.calls.tell(|t| t.up_since = Some(at));
        Ok(())
    }

    /// What the calls' programs write on standard error, beside their folder, which each call empties. One old file is kept.
    fn open_log(&self) -> io::Result<File> {
        let log = self.home.with_file_name("calls.log");
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_MOST) {
            let _ = std::fs::rename(&log, log.with_extension("log.1"));
        }
        // fail-open-allow: opened to write, not to read; the error goes to the caller, which then keeps no log
        OpenOptions::new().append(true).create(true).mode(0o600).open(log)
    }

    fn watch_call(&mut self) {
        let Some(call) = &mut self.call else { return };
        if !matches!(call.child.try_wait(), Ok(None)) || call.began.elapsed() > Duration::from_secs(MOST_S + 5) {
            self.end_call();
        }
    }

    /// Between calls no key opens the window: it gets a new one, and nobody is told it.
    fn end_key(&self) {
        let Some(time) = now() else { return };
        if let Ok(Some(window)) = self.door.windows.call(time) {
            let _ = self.door.windows.rekey_call(&window.id, time);
        }
    }

    /// End the child, all it started, its key, and the connection.
    fn end_call(&mut self) {
        let Some(mut call) = self.call.take() else { return };
        let group = i32::try_from(call.child.id()).unwrap_or(0);
        if matches!(call.child.try_wait(), Ok(None)) {
            signal_group(group, 15);
            let told = Instant::now();
            while matches!(call.child.try_wait(), Ok(None)) && told.elapsed() < HANG_UP {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        signal_group(group, 9);
        let _ = call.child.wait();
        note_in(call.log.as_mut(), &format!("the call ended after {} s", call.began.elapsed().as_secs()));
        let _ = call.line.shutdown(Shutdown::Both);
        self.end_key();
        self.calls.tell(|t| {
            t.up_since = None;
            t.last = Some((call.at, call.began.elapsed().as_secs()));
        });
    }
}
