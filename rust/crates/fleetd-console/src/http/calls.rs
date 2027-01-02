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
/// How long the program has to say what it lacks.
const CHECK: Duration = Duration::from_secs(20);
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
/// How long a press on Call waits for the call it announces.
const NEXT: Duration = Duration::from_secs(60);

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

/// The calling app for the phone, at the version we tried (docs/install.md says the same): a page reads it from the answer.
/// `own` is the version of our own build where the hub holds it ([`own_version`]).
fn app(own: Option<String>) -> Value {
    json!({
        "name": "baresip", "version": "96.1.7",
        "play": "https://play.google.com/store/apps/details?id=com.tutpro.baresip",
        "fdroid": "https://f-droid.org/packages/com.tutpro.baresip/",
        "github": "https://github.com/juha-h/baresip-studio/releases/tag/96.1.7",
        "own": own,
    })
}

/// Our own calling app: these three files in `<global>/fleet-call/`, put there by the owner and part of no repository.
const APK: &str = "FleetCall.apk";
const LICENSE: &str = "LICENSE.txt";

/// A regular file of that folder; a link is not followed.
fn own_file(global: &Path, name: &str) -> Option<(File, u64)> {
    let (file, meta) = fleetd_infra::fs::open_regular(&global.join("fleet-call").join(name)).ok()??;
    Some((file, meta.len()))
}

/// The line of version.txt, when all three files are there; else the app is offered to nobody.
fn own_version(global: &Path) -> Option<String> {
    own_file(global, APK).and(own_file(global, LICENSE))?;
    let mut text = String::new();
    own_file(global, "version.txt")?.0.take(100).read_to_string(&mut text).ok()?;
    Some(text.lines().next()?.trim().to_owned()).filter(|v| !v.is_empty())
}

/// The two addresses under `/fleet-call/`, fixed names, so nothing of an address goes into a path. Who may ask is the
/// caller's to check. -> the answer's head, the file and its length.
pub(super) fn own_download(global: &Path, path: &str) -> Option<(HttpResponse, File, u64)> {
    let (name, content_type, extra) = match path {
        "/fleet-call/FleetCall.apk" => (APK, "application/vnd.android.package-archive", "Content-Disposition: attachment; filename=\"FleetCall.apk\"\r\n"),
        "/fleet-call/LICENSE.txt" => (LICENSE, "text/plain; charset=utf-8", ""),
        _ => return None,
    };
    own_version(global)?;
    let (file, len) = own_file(global, name)?;
    Some((HttpResponse { status: 200, content_type: content_type.into(), body: Vec::new(), extra_headers: extra.into(), head_only: false }, file, len))
}

/// The words that start the release's own program for a call, or one sentence: what calls still need here. The program is
/// asked itself what it lacks; that starts it, so it is asked when fleetd starts and never for a page.
fn own_program(release: Option<&Path>, private: bool) -> Result<Vec<String>, String> {
    let script = release.map(|r| r.join("contrib/phone-call/call.py")).filter(|p| p.is_file())
        .ok_or("This copy of Fleet does not carry the calling program, so it cannot take calls.")?;
    if !private {
        return Err("Calls need the private network: set console.tailnet_bind to this computer's Tailscale address.".into());
    }
    let words = vec!["python3".to_owned(), "-I".to_owned(), script.to_string_lossy().into_owned()];
    let mut ask = std::process::Command::new(&words[0]);
    // With the PATH the program gets for a call.
    ask.args(&words[1..]).arg("--check").env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()));
    match fleetd_infra::child::capped(&mut ask, None, CHECK, 4096) {
        Ok(said) if said.ok() && said.out_text().trim().is_empty() => Ok(words),
        Ok(said) if said.ok() => Err(said.out_text().trim().to_owned()),
        Ok(_) => Err("The calling program did not say what it needs: run it with --check to see why.".into()),
        Err(_) => Err("Calls need python3 3.12 or later on this computer.".into()),
    }
}

#[derive(Default)]
pub(super) struct Calls {
    /// Why this console can take no call: the one thing it lacks, as the look at start found it.
    missing: Mutex<Option<String>>,
    /// The program is the release's own, so what it needs of the voice is known.
    own: AtomicBool,
    bell: Mutex<Option<UnixStream>>,
    told: Mutex<Told>,
    hang_up: AtomicBool,
    stop: AtomicBool,
    /// Whom the next call of this device is for, and since when ([`Calls::next_is_for`]).
    next: Mutex<Option<(String, String, Instant)>>,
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

    /// He pressed Call in `seat`'s own chat on the device `binding`: its next call is with that agent, once and within
    /// [`NEXT`]. No seat: with the voice.
    pub(super) fn next_is_for(&self, binding: &str, seat: &str) {
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = (!seat.is_empty()).then(|| (binding.to_owned(), seat.to_owned(), Instant::now()));
    }

    fn take_next(&self, binding: &str) -> Option<String> {
        let next = self.next.lock().unwrap_or_else(|e| e.into_inner()).take();
        next.filter(|(of, _, at)| of == binding && at.elapsed() < NEXT).map(|(_, seat, _)| seat)
    }

    /// Look once for the release's own program. -> its words; else why is kept for the page.
    pub(super) fn find(&self, private: bool, release: Option<&Path>) -> Option<Vec<String>> {
        let found = own_program(release, private);
        *self.missing.lock().unwrap_or_else(|e| e.into_inner()) = found.as_ref().err().cloned();
        self.own.store(found.is_ok(), Ordering::SeqCst);
        found.ok()
    }

    pub(super) fn missing(&self) -> Option<String> { self.missing.lock().unwrap_or_else(|e| e.into_inner()).clone() }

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

    /// What a page draws of it, for the signed-in device `device`: the calling app, and the state (on, off, other, or none
    /// with the one thing missing). The address is for the phone that may call alone.
    pub(super) fn calls_state(&self, device: &OwnerDevice, addr: SocketAddr, time: u64) -> io::Result<Value> {
        let mut state = self.line_state(device, addr, time)?;
        state["app"] = app(own_version(&self.store.global_dir()));
        let voice = self.calls.own.load(Ordering::SeqCst).then(|| self.chat.as_ref().and_then(|chat| chat.call_lacks())).flatten();
        if let Some(why) = voice {
            // Nothing to set up yet; a window that stands keeps its Off button and says it too.
            if state["state"] == "off" { state["state"] = json!("none"); }
            state["missing"] = json!(why);
        } else if state["state"] == "on" {
            // Calls work; the page says beside them that a text written for the voice does not count.
            if let Some(why) = self.chat.as_ref().and_then(|chat| chat.voice_rules_why()) {
                state["missing"] = json!(why);
            }
        }
        Ok(state)
    }

    fn line_state(&self, device: &OwnerDevice, addr: SocketAddr, time: u64) -> io::Result<Value> {
        if self.settings.call_program.is_empty() {
            return Ok(self.calls.missing().map_or_else(|| json!({"state": "none"}), |why| json!({"state": "none", "missing": why})));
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
        let Some(chat) = self.chat.upgrade() else { return };
        let Some(front) = chat.front_seat() else { return };
        // The call before goes first, while its key still tells the console that it is over.
        self.end_call();
        chat.call_is_for(&window.id, self.calls.take_next(&window.binding));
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
