
use super::device::{same_page, OwnerDevice};
use super::wire::HttpResponse;
use super::{token_equal, write_http_response, Console, Dispatch};
use crate::console_follow::CdpClient;
use crate::listen::ListenerKind;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The door that looks, and the door that presses. Both are POSTs a page of this console makes itself.
pub(super) const LOOK: &str = "/api/owner/agent/page";
pub(super) const PRESS: &str = "/api/owner/agent/page/press";

/// The folders the streams of `seat`'s browser sessions stand in, or why its page cannot be shown
/// (`SeatsDuty::browser_folders`).
pub type AgentPlace = Arc<dyn Fn(&str) -> Result<Vec<PathBuf>, &'static str> + Send + Sync>;

const NONE_OPEN: &str = "Nobody has opened a web page there.";
const CHANGED: &str = "It changed, look again. Nothing was typed.";
/// Who may look at once, in the whole server. A sign-in looks once: its newer look ends its older one.
const LOOKERS: usize = 4;
/// Pictures apart while nobody presses, and for `QUICK_FOR` after a press.
const SLOW: Duration = Duration::from_millis(333);
const QUICK: Duration = Duration::from_millis(100);
const QUICK_FOR: Duration = Duration::from_secs(5);
/// A click on a picture that was replaced longer ago than this is on another picture than the one seen.
const STALE: Duration = Duration::from_secs(3);
/// A look ends this long after the last press.
const IDLE: Duration = Duration::from_secs(600);
const TEXT_MAX: usize = 2000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(PoisonError::into_inner) }

/// What the reader of one agent knows now.
#[derive(Default)]
struct Seen {
    /// Counts the pictures that differ from the one before.
    n: u64,
    data: String,
    size: (u64, u64),
    tab: String,
    url: String,
    /// The last pictures that were replaced: which, when, and their size.
    gone: VecDeque<(u64, Instant, (u64, u64))>,
    /// Messages of presses, still to be sent.
    out: Vec<String>,
    pressed: Option<Instant>,
    ended: bool,
}

struct Reader {
    session: String,
    sessions: Vec<String>,
    seen: Mutex<Seen>,
    changed: Condvar,
    stop: AtomicBool,
}

#[derive(Default)]
struct Open {
    readers: BTreeMap<String, (Arc<Reader>, usize)>,
    lookers: BTreeMap<String, Arc<AtomicBool>>,
}

pub(crate) struct AgentPages {
    place: AgentPlace,
    open: Mutex<Open>,
}

/// One look: its reader, and the word that ends it when its sign-in looks anew.
struct Watching<'a> {
    pages: &'a AgentPages,
    seat: String,
    binding: String,
    reader: Arc<Reader>,
    over: Arc<AtomicBool>,
}

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        let mut open = lock(&self.pages.open);
        if open.lookers.get(&self.binding).is_some_and(|over| Arc::ptr_eq(over, &self.over)) { open.lookers.remove(&self.binding); }
        // The reader and its picture go with the last who looked through it.
        let last = open.readers.get_mut(&self.seat).filter(|(reader, _)| Arc::ptr_eq(reader, &self.reader)).is_some_and(|(_, count)| { *count -= 1; *count == 0 });
        if last {
            open.readers.remove(&self.seat);
            self.reader.stop.store(true, Ordering::SeqCst);
        }
    }
}

/// The sessions whose stream files stand in `folders`, each with its port.
fn sessions(folders: &[PathBuf]) -> BTreeMap<String, u16> {
    let mut found = BTreeMap::new();
    for entry in folders.iter().filter_map(|folder| std::fs::read_dir(folder).ok()).flatten().flatten() {
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|f| f.strip_suffix(".stream")) else { continue };
        if name.is_empty() || name.len() > 100 || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') { continue; }
        // A stream file that does not read is a session nobody can look at, which is what the page then says.
        let port = fleetd_infra::fs::read_regular(&entry.path()).ok().and_then(|bytes| String::from_utf8(bytes).ok()?.trim().parse::<u16>().ok()); // fail-open-allow: it shows less, never more
        if let Some(port) = port { found.entry(name.to_owned()).or_insert(port); }
    }
    found
}

/// The socket of the wanted session, else of "default", else of the first that answers.
fn connect(folders: &[PathBuf], wanted: &str) -> Option<(String, Vec<String>, CdpClient)> {
    let found = sessions(folders);
    let mut order: Vec<&String> = found.keys().collect();
    order.sort_by_key(|name| (name.as_str() != wanted, name.as_str() != "default"));
    let (name, client) = order.iter().find_map(|name| {
        CdpClient::connect(found[*name], "/?pacing=ack&maxFps=10").ok().map(|client| ((*name).clone(), client))
    })?;
    Some((name, found.keys().cloned().collect(), client))
}

/// The reader's own thread: take what comes, keep the newest, ask for the next picture no sooner than the pace says, and
/// hand the presses on. It ends when the last who looks has left, or the browser.
fn read(reader: &Reader, mut socket: CdpClient) {
    let (mut owed, mut asked) = (None::<Value>, Instant::now());
    while !reader.stop.load(Ordering::SeqCst) {
        let out = std::mem::take(&mut lock(&reader.seen).out);
        if out.iter().any(|message| socket.write_frame(0x1, message.as_bytes()).is_err()) { break; }
        let pace = if lock(&reader.seen).pressed.is_some_and(|at| at.elapsed() < QUICK_FOR) { QUICK } else { SLOW };
        if asked.elapsed() >= pace {
            if let Some(seq) = owed.take() {
                if socket.write_frame(0x1, json!({"type": "ack", "seq": seq}).to_string().as_bytes()).is_err() { break; }
                asked = Instant::now();
            }
        }
        let text = match socket.recv_text(Instant::now() + Duration::from_millis(30)) {
            Ok(Some(text)) => text,
            Err(why) if why.ends_with("read timed out") => continue,
            _ => break,
        };
        let Ok(mut message) = serde_json::from_str::<Value>(&text) else { continue };
        let mut seen = lock(&reader.seen);
        match message["type"].as_str() {
            Some("frame") => {
                owed = Some(message["seq"].take());
                let size = (message["metadata"]["deviceWidth"].as_f64().unwrap_or(0.0) as u64, message["metadata"]["deviceHeight"].as_f64().unwrap_or(0.0) as u64);
                let Value::String(data) = message["data"].take() else { continue };
                if data == seen.data && size == seen.size { continue; }
                let before = (seen.n, Instant::now(), seen.size);
                seen.gone.push_back(before);
                if seen.gone.len() > 64 { seen.gone.pop_front(); }
                (seen.n, seen.data, seen.size) = (seen.n + 1, data, size);
            }
            Some("url") => seen.url = message["url"].as_str().unwrap_or("").to_owned(),
            Some("tabs") => {
                let tabs = message["tabs"].as_array().map(Vec::as_slice).unwrap_or_default();
                let Some((at, tab)) = tabs.iter().enumerate().find(|(_, tab)| tab["active"] == true) else { continue };
                let id = ["tabId", "id", "targetId", "index"].iter().find_map(|key| tab.get(*key)).map_or_else(|| at.to_string(), Value::to_string);
                (seen.tab, seen.url) = (id, tab["url"].as_str().unwrap_or("").to_owned());
            }
            _ => continue,
        }
        drop(seen);
        reader.changed.notify_all();
    }
    let mut seen = lock(&reader.seen);
    (seen.ended, seen.data) = (true, String::new());
    drop(seen);
    reader.changed.notify_all();
}

/// The host of an address, which is all the record keeps of it: a path or a question can carry a token.
fn host(url: &str) -> String {
    let Some((_, rest)) = url.split_once("://") else { return url.split(':').next().unwrap_or("").chars().take(20).collect() };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit('@').next().unwrap_or("").chars().take(200).collect()
}

/// The messages a press is made of, and what the record says of it (nothing for a scroll). Never the text itself.
fn messages(press: &Value, (w, h): (u64, u64)) -> Option<(Vec<Value>, Option<String>)> {
    let at = |key: &str, most: u64| press[key].as_u64().filter(|v| *v <= most);
    match press["kind"].as_str()? {
        "click" => {
            let (x, y) = (at("x", w)?, at("y", h)?);
            let one = |event: &str| json!({"type": "input_mouse", "eventType": event, "x": x, "y": y, "button": "left", "clickCount": 1});
            Some((vec![one("mousePressed"), one("mouseReleased")], Some("click".to_owned())))
        }
        "scroll" => {
            let by = |key: &str| press[key].as_i64().unwrap_or(0).clamp(-2000, 2000);
            Some((vec![json!({"type": "input_mouse", "eventType": "mouseWheel", "x": at("x", w)?, "y": at("y", h)?, "deltaX": by("dx"), "deltaY": by("dy")})], None))
        }
        "text" => {
            let text = press["text"].as_str().filter(|t| !t.is_empty() && t.chars().count() <= TEXT_MAX)?;
            // One message a character: Chromium takes at most four in one key event and drops a longer one whole.
            let each = text.chars().map(|c| json!({"type": "input_keyboard", "eventType": "char", "text": c.to_string()})).collect::<Vec<_>>();
            // A text the person asked to have hidden is not even counted: its length says something of a password.
            let said = if press["hidden"] == true { "typed a hidden text".to_owned() } else { format!("typed {} characters", text.chars().count()) };
            Some((each, Some(said)))
        }
        "key" => {
            let key = press["key"].as_str()?;
            let code = [("Backspace", 8), ("Tab", 9), ("Enter", 13), ("Escape", 27), ("PageUp", 33), ("PageDown", 34), ("End", 35), ("Home", 36), ("ArrowLeft", 37), ("ArrowUp", 38), ("ArrowRight", 39), ("ArrowDown", 40), ("Delete", 46)]
                .iter().find(|(name, _)| *name == key)?.1;
            let one = |event: &str| json!({"type": "input_keyboard", "eventType": event, "key": key, "code": key, "windowsVirtualKeyCode": code});
            let mut down = one("keyDown");
            if key == "Enter" { down["text"] = json!("\r"); }
            Some((vec![down, one("keyUp")], Some(format!("key {key}"))))
        }
        _ => None,
    }
}

impl AgentPages {
    pub(crate) fn new(place: AgentPlace) -> Self { Self { place, open: Mutex::default() } }

    fn watch(&self, seat: &str, wanted: &str, binding: &str) -> Result<Watching<'_>, (u16, &'static str)> {
        let folders = (self.place)(seat).map_err(|why| (409, why))?;
        let over = Arc::new(AtomicBool::new(false));
        let mut open = lock(&self.open);
        if !open.lookers.contains_key(binding) && open.lookers.len() >= LOOKERS { return Err((503, "It is already watched in 4 places.")); }
        let standing = |open: &Open| open.readers.get(seat).filter(|(r, _)| !lock(&r.seen).ended && (wanted.is_empty() || r.session == wanted)).map(|(r, _)| Arc::clone(r));
        let mut connected = None;
        if standing(&open).is_none() {
            // A browser that hangs is waited for with the lock open: every press and every other look takes it.
            drop(open);
            connected = connect(&folders, wanted);
            open = lock(&self.open);
        }
        // One may stand there by now; then that one is used and the socket just made is dropped.
        let reader = match standing(&open) {
            Some(reader) => reader,
            None => {
                let (session, sessions, socket) = connected.ok_or((409, NONE_OPEN))?;
                let reader = Arc::new(Reader { session, sessions, seen: Mutex::default(), changed: Condvar::new(), stop: AtomicBool::new(false) });
                let own = Arc::clone(&reader);
                std::thread::Builder::new().name("agent-page".into()).spawn(move || read(&own, socket)).map_err(|_| (503, "Fleet could not look just now."))?;
                if let Some((old, _)) = open.readers.insert(seat.to_owned(), (Arc::clone(&reader), 0)) { old.stop.store(true, Ordering::SeqCst); }
                reader
            }
        };
        if let Some((_, count)) = open.readers.get_mut(seat) { *count += 1; }
        if let Some(older) = open.lookers.insert(binding.to_owned(), Arc::clone(&over)) { older.store(true, Ordering::SeqCst); }
        drop(open);
        Ok(Watching { pages: self, seat: seat.to_owned(), binding: binding.to_owned(), reader, over })
    }

    /// A press on the picture the person saw: the answer, and for one that went in the line of the record.
    fn press(&self, seat: &str, press: &Value) -> (u16, &'static str, Option<String>) {
        let Some(reader) = lock(&self.open).readers.get(seat).map(|(r, _)| Arc::clone(r)) else { return (409, CHANGED, None) };
        let mut seen = lock(&reader.seen);
        let of = |key: &str| press[key].as_str().unwrap_or("");
        if seen.ended || of("session") != reader.session || of("tab") != seen.tab || of("url") != seen.url { return (409, CHANGED, None); }
        if matches!(of("kind"), "click" | "scroll") {
            let shown = press["n"].as_u64().unwrap_or(0);
            let size = (press["w"].as_u64().unwrap_or(0), press["h"].as_u64().unwrap_or(0));
            // The picture that is up now is as old as nothing, however long it has stood.
            let fresh = shown == seen.n || seen.gone.iter().any(|(n, at, _)| *n == shown && at.elapsed() < STALE);
            if !fresh || size != seen.size { return (409, CHANGED, None); }
        }
        let Some((messages, record)) = messages(press, seen.size) else { return (400, "That is no press. Nothing was typed.", None) };
        seen.out.extend(messages.iter().map(Value::to_string));
        seen.pressed = Some(Instant::now());
        (200, "", record.map(|what| format!("{} \u{b7} {what}", host(&seen.url))))
    }
}

/// A look as it was let in: what it is checked by while it runs.
pub(super) struct Look {
    seat: String,
    session: String,
    cookie: String,
    binding: String,
    addr: SocketAddr,
}

fn refused(status: u16, why: &str) -> Dispatch {
    let mut response = HttpResponse::json(status, json!({"error": why}));
    response.extra_headers.push_str("Cache-Control: no-store\r\n");
    Dispatch::Response(response)
}

impl Console {
    fn page_holds(&self, cookie: &str, binding: &str) -> bool {
        let login = binding.rsplit_once('/').map_or(binding, |(login, _)| login);
        !cookie.is_empty() && self.authority.valid_device_cookie(cookie, binding) && self.settings.owner_logins.iter().any(|owner| owner == login)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn agent_page<S: Read>(&self, path: &str, request: &crate::http::HttpRequest, body: &mut S, listener: ListenerKind, addr: SocketAddr, device: Option<&OwnerDevice>) -> Dispatch {
        let asked = self.write_payload(request, body);
        let cookie = super::cookie_value(request.header("cookie"), "fleet_owner");
        let device = device.filter(|d| {
            same_page(request, listener) && request.header("x-fleet-window").is_none() && request.header("x-fleet-page").is_some_and(|t| token_equal(t, &self.write_token)) && self.page_holds(&cookie, &d.binding)
        });
        let Some(device) = device else { return refused(403, if path == LOOK { "Sign in as the owner on your own device to see this." } else { "Press this on a device where you are signed in. Nothing was typed." }) };
        let Some(pages) = self.decisions.as_ref().and_then(|d| d.agent_pages()) else { return refused(404, "No agent's web page is reached from here.") };
        let asked = match asked { Ok(asked) => asked, Err(response) => return Dispatch::Response(response) };
        let of = |key: &str| asked[key].as_str().unwrap_or("").to_owned();
        let seat = of("seat");
        if path == LOOK {
            return Dispatch::Look(Box::new(Look { seat, session: of("session"), cookie, binding: device.binding.clone(), addr }));
        }
        let (status, why, record) = pages.press(&seat, &asked);
        let response = if status == 200 { let mut r = HttpResponse::json(200, json!({"ok": true})); r.extra_headers.push_str("Cache-Control: no-store\r\n"); r } else { HttpResponse::json(status, json!({"error": why})) };
        Dispatch::Response(match record {
            Some(what) => self.with_write_receipt(PRESS, response, &format!("{} \u{b7} {seat} \u{b7} {what}", device.binding)),
            None => response,
        })
    }

    /// The stream of one look: the newest picture whenever there is a newer one, until the person leaves, is signed out,
    /// looks anew, presses nothing for ten minutes, or the browser goes.
    pub(super) fn serve_look<S: Write>(&self, stream: &mut S, look: &Look, closing: &AtomicBool) -> io::Result<()> {
        let Some(pages) = self.decisions.as_ref().and_then(|d| d.agent_pages()) else { return Ok(()) };
        let watching = match pages.watch(&look.seat, &look.session, &look.binding) {
            Ok(watching) => watching,
            Err((status, why)) => return write_http_response(stream, HttpResponse::json(status, json!({"error": why})), false),
        };
        let Some(_place) = self.stream_place(stream)? else { return Ok(()) };
        let reader = &watching.reader;
        let (started, mut asked, mut beat) = (Instant::now(), Instant::now(), Instant::now());
        let (mut sent, mut at, mut opened) = (0, String::new(), false);
        let why = loop {
            if closing.load(Ordering::SeqCst) { return Ok(()); }
            if watching.over.load(Ordering::SeqCst) { break "You are looking somewhere else now."; }
            if asked.elapsed() >= Duration::from_secs(2) {
                asked = Instant::now();
                let still = matches!(self.lookup_device(look.addr), Some(crate::http::DeviceMatch::Verified(d)) if d.binding == look.binding);
                if !still || !self.page_holds(&look.cookie, &look.binding) { break "You are signed out."; }
            }
            let (mut events, ended, idle) = {
                let mut seen = lock(&reader.seen);
                if seen.n == sent && !seen.ended {
                    seen = reader.changed.wait_timeout(seen, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
                }
                let mut events = String::new();
                let now = json!({"session": reader.session, "sessions": reader.sessions, "tab": seen.tab, "url": seen.url}).to_string();
                if now != at {
                    events = format!("event: at\ndata: {now}\n\n");
                    at = now;
                }
                if seen.n != sent {
                    sent = seen.n;
                    events.push_str(&format!("event: frame\ndata: {}\n\n", json!({"n": seen.n, "w": seen.size.0, "h": seen.size.1, "data": seen.data})));
                }
                // One line of the record a look, once there is an address to name.
                let opens = (!opened && !seen.url.is_empty()).then(|| host(&seen.url));
                if let Some(host) = &opens {
                    opened = true;
                    let _ = self.authority.record_console_write(LOOK, 200, &format!("{} \u{b7} {} \u{b7} {host} \u{b7} opened its web page", look.binding, look.seat));
                }
                (events, seen.ended, seen.pressed.map_or(started, |p| p.max(started)).elapsed() >= IDLE)
            };
            // One who left is only noticed by a write, so a still page says nothing now and then.
            if events.is_empty() && beat.elapsed() >= Duration::from_secs(1) { events = ":\n\n".to_owned(); }
            if !events.is_empty() {
                beat = Instant::now();
                stream.write_all(events.as_bytes())?;
                stream.flush()?;
            }
            if ended { break NONE_OPEN; }
            if idle { break "Nothing was pressed for ten minutes."; }
        };
        write!(stream, "event: over\ndata: {}\n\n", json!({"why": why}))?;
        stream.flush()
    }
}
