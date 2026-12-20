//! `CONSOLE_PICTURES=<dir>` also draws the pages at 390, 650 and 1440 px; `CONSOLE_PICTURES_ESTATE=<dir>` draws them over a
//! copied estate (its `_global` and `chat`) instead of the fixture. Both are set by hand; a suite run sets neither.

use super::*;
use crate::http::OwnerDevice;
use crate::{start_console_http, ChatPage, Console, ConsoleDoorBackend, ConsoleSettings, DecisionStore, HttpServerHandle, ListenerKind, OwnerDoor, OwnerDoorSettings};
use std::net::TcpListener;
use std::sync::Arc;

const STEP: Duration = Duration::from_secs(30);

struct Page {
    cdp: CdpClient,
    _browser: BrowserGuard,
}

impl Page {
    /// None on a host with no headless browser, named on stderr.
    fn launch(test: &str) -> Option<Self> { Self::launch_with(test, &[]) }

    /// As `launch`, with more browser switches.
    fn launch_with(test: &str, extra: &[&str]) -> Option<Self> {
        let Some((bin, _)) = find_browser_binary(None) else {
            eprintln!("SKIPPED: {test} — no headless chromium binary on this host");
            return None;
        };
        let (browser, port) = spawn_headless_chromium(&bin, extra).expect("spawn headless chromium");
        let mut page = Self { cdp: CdpClient::connect(port, &cdp_page_ws_path(port).unwrap()).unwrap(), _browser: browser };
        for domain in ["Page.enable", "Runtime.enable", "Network.enable"] { page.call(domain, json!({})); }
        page.call("Emulation.setFocusEmulationEnabled", json!({"enabled": true}));
        Some(page)
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.cdp.call(method, params, STEP, &mut |_| {}).unwrap_or_else(|e| panic!("{e}"))
    }

    fn size(&mut self, width: u32, height: u32) {
        self.call("Emulation.setDeviceMetricsOverride", json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": width < 768}));
    }

    fn open(&mut self, url: &str) {
        let st = open_page(&mut self.cdp, url).unwrap_or_else(|e| panic!("open_page({url}): {e}"));
        assert_eq!((st.status, st.page_errors), (200, 0), "{url}: HTTP status and script errors");
    }

    /// The value of a script expression; a promise is awaited.
    fn js(&mut self, expression: &str) -> Value {
        let got = self.call("Runtime.evaluate", json!({"expression": expression, "returnByValue": true, "awaitPromise": true}));
        assert!(got.get("exceptionDetails").is_none(), "{expression}: {got}");
        got["result"]["value"].clone()
    }

    fn is(&mut self, expression: &str) -> bool {
        self.js(&format!("!!({expression})")) == json!(true)
    }

    /// Whether `expression` comes true in one of the frames the page draws within `patience`. The page itself looks, frame by
    /// frame; a page that leaves for another while it looks is asked again there.
    fn within(&mut self, patience: Duration, expression: &str) -> bool {
        const MOVES: usize = 20;
        let look = format!(
            "new Promise(ok => {{ const from = performance.now(); const look = () => {{ let seen = false; try {{ seen = !!({expression}); }} catch {{}} \
             if (seen || performance.now() - from > {}) ok(seen); else requestAnimationFrame(look); }}; look(); }})",
            patience.as_millis()
        );
        for _ in 0..MOVES {
            let asked = self.cdp.call("Runtime.evaluate", json!({"expression": look, "returnByValue": true, "awaitPromise": true}), patience + STEP, &mut |_| {});
            match asked {
                Ok(got) if got.get("exceptionDetails").is_none() => return got["result"]["value"] == json!(true),
                _ => {}
            }
        }
        false
    }

    fn type_text(&mut self, text: &str) {
        self.call("Input.insertText", json!({"text": text}));
    }

    fn press(&mut self, key: &str, code: u32) {
        let mut down = json!({"type": "keyDown", "key": key, "code": key, "windowsVirtualKeyCode": code});
        if key == "Enter" { down["text"] = json!("\r"); }
        self.call("Input.dispatchKeyEvent", down);
        self.call("Input.dispatchKeyEvent", json!({"type": "keyUp", "key": key, "code": key, "windowsVirtualKeyCode": code}));
    }

    /// Move the mouse to the middle of the first element `selector` names, and press it when asked. False: no such element in sight.
    fn mouse(&mut self, selector: &str, click: bool) -> bool {
        let at = self.js(&format!("(() => {{ const e = document.querySelector({}); if (!e) return null; e.scrollIntoView({{block: 'nearest'}}); const r = e.getBoundingClientRect(); return r.width && r.height ? [r.x + r.width / 2, r.y + Math.min(r.height / 2, 20)] : null; }})()", json!(selector)));
        let Some(at) = at.as_array() else { return false };
        let kinds: &[&str] = if click { &["mouseMoved", "mousePressed", "mouseReleased"] } else { &["mouseMoved"] };
        for kind in kinds {
            self.call("Input.dispatchMouseEvent", json!({"type": kind, "x": at[0], "y": at[1], "button": if *kind == "mouseMoved" { "none" } else { "left" }, "clickCount": 1}));
        }
        true
    }

    fn picture(&mut self, path: &Path) {
        let got = self.call("Page.captureScreenshot", json!({"format": "png"}));
        let bytes = fleetd_infra::crypto::base64_decode(got["data"].as_str().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

/// A console over `root` on its own loopback port, and an owner session on it.
struct Served {
    root: PathBuf,
    port: u16,
    session: String,
    console: Arc<Console>,
    http: HttpServerHandle,
    keep: bool,
    /// Raised when the test ends: the tailnet door stops taking connections.
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect((HUB_AT, self.port));
        if !self.keep { let _ = std::fs::remove_dir_all(&self.root); }
    }
}

/// Where a person writes from (the module's head names the three).
#[derive(Clone, Copy, PartialEq)]
enum Door { Owner, Window, Device }

/// The hub's tailnet name, as MagicDNS gives it, and where the test's browser finds it: the console's own port on a second
/// loopback address, answered as the tailnet listener answers the person's own device.
const HUB: &str = concat!("sams-hub.tail1", ".ts", ".net");
const HUB_AT: &str = "127.0.0.2";

/// A request body, and the answer to it, without a socket: how the personal device speaks to the console here.
struct Wire(std::io::Cursor<Vec<u8>>, Vec<u8>);

impl Read for Wire { fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> { self.0.read(buf) } }

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.1.extend_from_slice(buf); Ok(buf.len()) }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

/// The console (1) and the person's own device (5), as the tailnet numbers them (tests/first_screen.rs).
fn peer_ip(n: u8) -> std::net::Ipv4Addr { std::net::Ipv4Addr::new(100, 64, 0, n) }

impl Served {
    fn over(root: PathBuf, keep: bool) -> Self {
        let (global, chat) = (root.join("_global"), root.join("chat"));
        for dir in [&global, &chat] { std::fs::create_dir_all(dir).unwrap(); }
        let decisions = Arc::new(DecisionStore::new(global.clone(), chat.clone(), root.clone()));
        let backend = Arc::new(ConsoleDoorBackend::new(Arc::clone(&decisions)));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let door = OwnerDoorSettings { state_root: root.clone(), console_port: port, ..Default::default() };
        let door = Arc::new(OwnerDoor::new_unpublished(door, backend.clone()).unwrap());
        let session = door.mint_session().unwrap();
        let policy = json!({"console.tailnet_bind": peer_ip(1).to_string(), "console.tailnet_peers": [peer_ip(1).to_string(), peer_ip(5).to_string()],
            "console.owner_devices": ["sam@example.invalid/phone"], "console.worker_devices": ["build/worker"]});
        let policy = policy.as_object().unwrap().clone();
        let mut settings = ConsoleSettings { port, stream_hold_s: 86_400, ..Default::default() };
        settings.apply_overrides(&policy);
        let console = Console::try_new(root.clone(), settings, Some("tok".into()), door, backend).unwrap()
            .with_owner_device_lookup(Arc::new(move |peer| {
                if peer.ip() != peer_ip(5) { return None; }
                OwnerDevice::verified(&policy, &std::collections::BTreeSet::from(["build".to_owned()]),
                    ("sam@example.invalid".into(), "phone".into(), "sams-phone.example.invalid".into()))
            }))
            .with_global_root(global.clone())
            .with_decisions(decisions)
            .with_chat(Arc::new(ChatPage::with_settings_root(&chat, &root, &global)))
            .with_tailnet_name(HUB.into());
        let console = Arc::new(console);
        let http = start_console_http(listener, Arc::clone(&console), ListenerKind::Loopback).unwrap();
        Self { root, port, session, console, http, keep, stop: Arc::default() }
    }

    /// The whole answer to a write from the person's own device.
    fn device(&self, path: &str, headers: &str, body: &str) -> String {
        self.ask_from_device("POST", path, headers, body)
    }

    /// The whole answer to any request from the person's own device, over the tailnet.
    fn ask_from_device(&self, method: &str, path: &str, headers: &str, body: &str) -> String {
        let at = format!("{}:{}", peer_ip(1), self.port);
        let raw = format!("{method} {path} HTTP/1.1\r\nHost: {at}\r\nOrigin: http://{at}\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len());
        let mut wire = Wire(std::io::Cursor::new(raw.into_bytes()), Vec::new());
        self.console.handle_peer(&mut wire, (peer_ip(5), 42_000).into(), ListenerKind::Tailnet).unwrap();
        String::from_utf8_lossy(&wire.1).into_owned()
    }

    /// The person's own device, signed in with its one press: the cookie it carries from then on.
    fn device_cookie(&self) -> String {
        let signed = self.device("/api/owner/device", "X-Fleet-Device: sign-in\r\n", "");
        signed.split("Set-Cookie: ").nth(1).unwrap_or_else(|| panic!("the device signs in: {signed:.300}")).split(';').next().unwrap().to_owned()
    }

    /// The tailnet door for a real browser: `HUB` on the console's port, every connection answered as the person's own
    /// device (peer 5) on the tailnet listener, until the test ends. False when the second loopback address is not free.
    fn tailnet_door(&self) -> bool {
        let Ok(listener) = TcpListener::bind((HUB_AT, self.port)) else { return false };
        let (console, stop) = (Arc::clone(&self.console), Arc::clone(&self.stop));
        // Drop raises `stop` and knocks once, so the waiting accept wakes to see it.
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let (Ok(mut conn), false) = (conn, stop.load(Ordering::SeqCst)) else { break };
                let Ok(from) = conn.peer_addr() else { continue };
                let console = Arc::clone(&console);
                std::thread::spawn(move || { let _ = console.handle_peer(&mut conn, (peer_ip(5), from.port()).into(), ListenerKind::Tailnet); });
            }
        });
        true
    }

    /// A page as `door` opens it.
    fn at(&self, door: Door, path: &str) -> String {
        if door == Door::Device { format!("http://{HUB}:{}{path}", self.port) } else { self.url(path) }
    }

    /// The owner's write receipts, one (route, status, device) each.
    fn receipts(&self) -> Vec<(String, u64, String)> {
        let text = std::fs::read_to_string(self.root.join("run/owner-writes.jsonl")).unwrap_or_default();
        text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|r| (r["route"].as_str().unwrap_or("").to_owned(), r["status"].as_u64().unwrap_or(0), r["device"].as_str().unwrap_or("").to_owned()))
            .collect()
    }

    /// The hub's window asks, the person compares the code on their device and approves it there, and the window checks.
    fn approve_window(&self, page: &mut Page, path: &str) {
        page.open(&self.url(path));
        // Navigation and a nonempty rectangle do not prove the first click will land on the button.
        // Wait for the page to draw it under the pointer, then distinguish a missed click from a failed response.
        assert!(page.within(STEP, "document.readyState === 'complete' && document.querySelector('#ask-window')"));
        assert!(page.mouse("#ask-window", false) && page.within(STEP, "document.querySelector('#ask-window:hover')"),
            "the request button is under the pointer");
        page.js("document.querySelector('#ask-window').addEventListener('click', () => window.askClicked = true, {once:true})");
        assert!(page.mouse("#ask-window", true), "the window offers to ask for approval");
        assert!(page.is("window.askClicked"), "the request button received the browser click");
        assert!(page.within(STEP, "document.querySelector('#hub-window p').textContent.startsWith('Code ')"), "the window shows a code after receiving the click");
        let signed = self.device("/api/owner/device", "X-Fleet-Device: sign-in\r\n", "");
        let cookie = signed.split("Set-Cookie: ").nth(1).expect("the device signs in").split(';').next().unwrap();
        let head = format!("Cookie: {cookie}\r\nX-Fleet-Page: tok\r\n");
        let listed = self.device("/api/window/list", &head, "{}");
        let listed: Value = serde_json::from_str(listed.split_once("\r\n\r\n").unwrap().1).unwrap();
        let shown = page.js("document.querySelector('#hub-window p').textContent");
        assert!(shown.as_str().unwrap().contains(listed["pending"]["code"].as_str().unwrap()), "the same code on both: {shown} {listed}");
        let done = self.device("/api/window/approve", &head, &json!({"id": listed["pending"]["id"]}).to_string());
        assert!(done.starts_with("HTTP/1.1 200"), "{done:.200}");
        assert!(page.mouse("#check-window", true), "the window offers to check");
    }

    fn url(&self, path: &str) -> String { format!("http://127.0.0.1:{}{path}", self.port) }

    fn sign_in(&self, page: &mut Page) {
        page.call("Network.setCookie", json!({"name": "fleet_owner", "value": self.session, "url": self.url("/")}));
    }

    fn rows(&self, room: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.root.join("chat").join(format!("{room}.jsonl"))).unwrap_or_default();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn append(&self, room: &str, row: &Value) {
        let path = self.root.join("chat").join(format!("{room}.jsonl"));
        let mut f = std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
        writeln!(f, "{row}").unwrap();
    }
}

fn row(id: usize, from: &str, text: &str) -> Value {
    json!({"id": format!("a{id:011x}"), "from": from, "text": text, "ts": format!("2026-12-03T10:{:02}:00Z", id % 60)})
}

/// A busy room: forty rows of agents, long ones among them, and a run of automatic ones.
fn estate(tag: &str) -> Served {
    let root = std::env::temp_dir().join(format!("console-browser-{tag}-{}-{}", std::process::id(), CDP_PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(root.join("_global")).unwrap();
    std::fs::create_dir_all(root.join("chat/dm")).unwrap();
    std::fs::write(root.join("_global/settings.json"), json!({"chat.owner_names": ["sam"]}).to_string()).unwrap();
    std::fs::write(root.join("chat/.roster.json"), json!({"seat-one": {"last_seen": 1.0}, "seat-two": {"last_seen": 1.0}, "helper": {"last_seen": 1.0}}).to_string()).unwrap();
    let served = Served::over(root, false);
    for i in 1..=34 {
        let long = "The gate ran on two machines and both agree with the reading of this morning. ".repeat(20);
        served.append("alpha", &row(i, if i % 2 == 0 { "seat-one" } else { "seat-two" }, if i % 7 == 0 { &long } else { "a short line of work" }));
    }
    for i in 35..=38 {
        let mut auto = row(i, "ask-close", "seat-one closed your ask");
        auto["origin"] = json!("fleetd");
        served.append("alpha", &auto);
    }
    served.append("alpha", &row(39, "seat-one", "@sam which day for the move?"));
    let mut reply = row(40, "seat-two", "Thursday is free for me.");
    reply["reply_to"] = json!("a00000000027");
    reply["rfrom"] = json!("seat-one");
    reply["rts"] = json!("2026-12-03T10:39:00Z");
    served.append("alpha", &reply);
    served.append("beta", &row(1, "seat-two", "beta only"));
    let lane = fleetd_chat::store::dm_room("seat-one");
    served.append(&format!("dm/{}", lane.trim_start_matches("dm-")), &row(1, "seat-two", "between agents"));
    served
}

/// A signal can interrupt a blocking read; the bytes it was waiting for are still the thing asked for, so the read is
/// retried — the same retry `http_request_local` already makes for its own socket in console_follow.rs.
fn read_piece<S: Read>(stream: &mut S, part: &mut [u8]) -> usize {
    loop {
        match stream.read(part) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(n) => return n,
            Err(e) => panic!("the stream read failed: {e}"),
        }
    }
}

/// A read interrupted once still delivers the bytes behind it.
#[test]
fn a_read_interrupted_by_a_signal_is_retried() {
    struct InterruptedOnce(bool);
    impl Read for InterruptedOnce {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 {
                self.0 = false;
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            buf[0] = b'x';
            Ok(1)
        }
    }
    let mut s = InterruptedOnce(true);
    let mut buf = [0u8; 4];
    assert_eq!(read_piece(&mut s, &mut buf), 1);
    assert_eq!(buf[0], b'x');
}

/// An open chat page holds a stream. Stopping the console ends it, and a reader who left gives its place back.
#[test]
fn an_open_chat_page_never_holds_up_a_restart_nor_keeps_its_place_after_leaving() {
    let s = estate("stream");
    let open = || {
        let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
        c.set_read_timeout(Some(STEP)).unwrap();
        write!(c, "GET /chat/alpha?stream=1 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", s.port).unwrap();
        let (mut seen, mut part) = (String::new(), [0u8; 512]);
        while !seen.contains("event: hello") {
            let n = read_piece(&mut c, &mut part);
            assert!(n > 0, "the stream closed: {seen}");
            seen.push_str(&String::from_utf8_lossy(&part[..n]));
        }
        c
    };
    let mut held = open();
    s.append("alpha", &row(60, "seat-one", "one more"));
    let (mut seen, mut part) = (String::new(), [0u8; 512]);
    while !seen.contains("event: change") {
        let n = read_piece(&mut held, &mut part);
        assert!(n > 0, "no change arrived: {seen}");
        seen.push_str(&String::from_utf8_lossy(&part[..n]));
    }
    // As many readers come and go as there are places. Each is missed at its second quiet beat at the latest, and the reader
    // who stays hears a third only after that.
    for _ in 0..ConsoleSettings::default().max_streams() - 1 { drop(open()); }
    let mut beats = 0;
    while beats < 3 {
        let n = read_piece(&mut held, &mut part);
        assert!(n > 0, "the stream closed after {beats} beats");
        beats += String::from_utf8_lossy(&part[..n]).matches(":\n\n").count();
    }
    // A reader who left is only noticed when its next quiet beat write fails (~5 s each, STREAM_BEAT in http.rs),
    // and a HEAD probe holds no stream of its own to fail, so ask again until a place frees rather than racing
    // the second beat. Two steps cover two beats plus slack; a refusal past that is the bug this guards.
    let deadline = Instant::now() + STEP * 2;
    let mut status = http_request_local(s.port, "HEAD", "/chat/alpha?stream=1").unwrap().0;
    while status != 200 && Instant::now() < deadline {
        std::thread::yield_now();
        status = http_request_local(s.port, "HEAD", "/chat/alpha?stream=1").unwrap().0;
    }
    assert_eq!(status, 200, "readers who left still hold every place");
    // A stream here lasts a day, so stopping comes back only because it ends the streams that are open.
    s.http.stop();
    let left = held.read_to_end(&mut Vec::new());
    assert!(left.is_ok(), "the open page's stream was ended, not cut: {left:?}");
}

const IN_SIGHT: &str = "(() => { const t = document.querySelector('form[data-write] textarea'); if (!t) return false; const r = t.getBoundingClientRect(); return r.height > 0 && r.top >= 0 && r.bottom <= innerHeight && r.left >= 0 && r.right <= innerWidth; })()";
const NEWEST_IN_SIGHT: &str = "(() => { const a = [...document.querySelectorAll('#rows article')].pop(); if (!a) return false; const r = a.getBoundingClientRect(), b = document.querySelector('form[data-write]')?.getBoundingClientRect(); return r.bottom > 0 && r.bottom <= (b ? b.top : innerHeight) + 1; })()";

#[test]
fn a_signed_in_person_holds_a_conversation_on_the_chat_page() {
    // skip-vacuity-allow: the land gate places a console-touching tip on a node with the browser (scripts/land --require browser), where this runs; a node without one names the skip
    let Some(mut p) = Page::launch("a_signed_in_person_holds_a_conversation_on_the_chat_page") else { return };
    let s = estate("talk");
    s.sign_in(&mut p);
    conversation(p, &s, Door::Owner);
}

/// The tab drawn on the hub has no session of its own; one approval from the person's device gives it the same box.
#[test]
fn a_hub_window_approved_once_holds_the_same_conversation() {
    // skip-vacuity-allow: as above, the land gate's node has the browser
    let Some(mut p) = Page::launch("a_hub_window_approved_once_holds_the_same_conversation") else { return };
    let s = estate("window");
    p.size(1440, 900);
    s.approve_window(&mut p, "/chat/alpha");
    assert!(p.within(STEP, IN_SIGHT), "the box is in sight once the window is approved, without a reload");
    conversation(p, &s, Door::Window);
}

#[test]
fn his_own_device_writes_in_a_room_and_the_room_shows_it() {
    let s = estate("device-wire");
    let head = format!("Cookie: {}\r\n", s.device_cookie());
    let body = |answer: String| { assert!(answer.starts_with("HTTP/1.1 200"), "{answer:.400}"); answer.split_once("\r\n\r\n").unwrap().1.to_owned() };
    let page = body(s.ask_from_device("GET", "/chat/alpha", &head, ""));
    assert!(page.contains(r#"<form class="post" data-write="chat""#), "his device's room has the box");
    assert!(page.contains(r#"data-key="tok""#), "and the token its writes carry");
    let sent = body(s.ask_from_device("POST", "/api/owner/chat", &format!("{head}X-Fleet-Page: tok\r\n"), &json!({"room": "alpha", "text": "from my phone"}).to_string()));
    assert!(sent.contains(r#""ok":true"#), "{sent}");
    let last = s.rows("alpha").pop().unwrap();
    assert_eq!((&last["text"], &last["from"], &last["origin"]), (&json!("from my phone"), &json!("sam"), &json!("web")), "the row is his own: {last}");
    assert!(s.receipts().contains(&("/api/owner/chat".into(), 200, "sam@example.invalid/phone".into())), "the receipt names his device: {:?}", s.receipts());
    assert!(body(s.ask_from_device("GET", "/chat/alpha", &head, "")).contains("from my phone"), "the room shows it");
    let stream = s.ask_from_device("GET", "/chat/alpha?stream=1&max_events=1", &head, "");
    assert!(stream.contains("text/event-stream") && stream.contains("event: hello"), "answers arrive on the room's stream: {stream:.300}");
}

/// The same conversation from his own browser over the tailnet: an address that is not this computer's and not a secure
/// context, signed in by the page's own button. This is where he was when he said chat still was not interactive.
#[test]
fn his_own_device_holds_the_same_conversation_over_the_tailnet() {
    // skip-vacuity-allow: as above, the land gate's node has the browser
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    let Some(mut p) = Page::launch_with("his_own_device_holds_the_same_conversation_over_the_tailnet", &[&rule]) else { return };
    let s = estate("device");
    assert!(s.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", s.port);
    p.size(1440, 900);
    p.open(&s.at(Door::Device, "/chat/alpha"));
    assert!(p.is("!document.querySelector('form[data-write] textarea')"), "before the press his device only reads");
    assert!(p.mouse("#owner-device-sign-in", true), "the page offers Sign in on this device");
    assert!(p.within(STEP, "document.readyState === 'complete' && document.querySelector('form[data-write] textarea')"), "after the press the room has the box");
    conversation(p, &s, Door::Device);
    assert!(s.receipts().iter().any(|r| r == &("/api/owner/chat".to_owned(), 200, "sam@example.invalid/phone".to_owned())), "every message names his device: {:?}", s.receipts());
}

/// Every step a person takes in a room, and every one that fails named, so a red run says what exactly is broken.
fn conversation(mut p: Page, s: &Served, door: Door) {
    let window = door == Door::Window;
    // A window is read only until its script has shown its approval, on every page it opens.
    let go = |p: &mut Page, path: &str| {
        p.open(&s.at(door, path));
        assert!(!window || p.within(STEP, "document.querySelector('#approved-window') && document.querySelector('form[data-write] textarea')"), "{path}: the approved window has no box");
    };
    let mut broken: Vec<String> = Vec::new();
    let mut check = |ok: bool, what: &str| if !ok { broken.push(what.to_owned()) };

    // The approved window says until when, in the reader's own time, and nothing that ticks.
    for (w, most) in [(1440, 48), (390, 84)] {
        if !window { break; }
        p.size(w, 900);
        go(&mut p, "/chat/alpha");
        let line = p.js("(() => { const a = document.querySelector('#approved-window'); return [a.innerText.trim().replace(/\\s+/g, ' '), a.getBoundingClientRect().height]; })()");
        let (words, tall) = (line[0].as_str().unwrap_or(""), line[1].as_f64().unwrap_or(1e9));
        check(words.starts_with("You can write here until ") && !["UTC", "left", "phone"].iter().any(|w| words.contains(w)), &format!("{w} px: the line says until when: {words}"));
        check(tall <= f64::from(most), &format!("{w} px: the approved line is {tall} px high, over {most}"));
    }

    for (w, h) in [(1440, 900), (650, 900), (390, 844)] {
        p.size(w, h);
        go(&mut p, "/chat/alpha");
        check(p.is(IN_SIGHT), &format!("{w} px: the box is in sight when the room opens"));
        check(p.is(NEWEST_IN_SIGHT), &format!("{w} px: the newest message is in sight, above the box"));
        check(p.is("document.documentElement.scrollWidth <= innerWidth"), &format!("{w} px: nothing sideways"));
        p.size(w, 520);
        check(p.within(STEP, NEWEST_IN_SIGHT), &format!("{w} px: it stays in sight when a keyboard takes half the window"));
        p.size(w, h);
        p.js("(document.querySelector('#rows').scrollTop = 0, scrollTo(0, 0))");
        check(p.is(IN_SIGHT), &format!("{w} px: the box stays in sight while older messages are read"));
    }

    // Automatic rows are one folded line; people's words are not.
    p.size(1440, 900);
    go(&mut p, "/chat/alpha");
    check(p.is("[...document.querySelectorAll('#rows details.auto:not([open])')].some(d => d.querySelectorAll('article').length === 4 && d.querySelector('summary').textContent.includes('4'))"), "four automatic rows are one folded line that says four");
    check(p.is("[...document.querySelectorAll('#rows article')].pop().querySelector('.quote')?.textContent.includes('which day')"), "a reply shows the message it answers as a quote");
    check(p.is("[...document.querySelectorAll('#rows article.you')].length === 1"), "the one message that names the reader stands out");
    check(p.is("(() => { const t = [...document.querySelectorAll('#rows .txt')].find(t => t.textContent.length > 500); return t && t.getBoundingClientRect().height < 320; })()"), "a long message is shortened until opened");
    let lines = p.js("(() => { const t = [...document.querySelectorAll('#rows article.long:not(.open) .txt')].pop(); return Math.round(t.getBoundingClientRect().height / parseFloat(getComputedStyle(t).lineHeight)); })()");
    check((11..=12).contains(&lines.as_u64().unwrap_or(0)), &format!("a long message shows twelve lines on a wide page, not {lines}"));
    check(p.mouse("#rows article .whole", true) && p.within(STEP, "[...document.querySelectorAll('#rows article.open .txt')].some(t => t.scrollHeight <= t.clientHeight + 1 && t.textContent.length > 900)"), "a long message opens whole on a press");

    // Type and press Enter, with the answer held back: the message is there at once, the box is empty for the next one.
    p.js("window.held = []; window.realFetch = fetch; window.fetch = (u, o) => o?.method === 'POST' && String(u).endsWith('/chat') ? new Promise(go => held.push(() => go(realFetch(u, o)))) : realFetch(u, o); 0");
    check(p.mouse("form[data-write] textarea", true), "the box takes a click");
    p.type_text("hello from the page");
    p.press("Enter", 13);
    check(p.is("document.querySelector('#rows').textContent.includes('hello from the page')"), "the message shows at once, before the console answers");
    check(p.is("document.querySelector('form[data-write] textarea').value === ''"), "the box is empty at once");
    p.js("held.splice(0).forEach(go => go()); window.fetch = realFetch; 0");
    check(p.within(STEP, "[...document.querySelectorAll('#rows article[data-id]:not(.pending)')].some(a => a.textContent.includes('hello from the page'))"), "the room shows it as sent");
    let last = s.rows("alpha").pop().unwrap();
    let (text, origin) = if window { ("[from an approved window] hello from the page", "approved-window") } else { ("hello from the page", "web") };
    check(last["text"] == json!(text) && last["from"] == json!("sam") && last["origin"] == json!(origin), &format!("the row is the person's own: {last}"));
    if window {
        check(p.within(STEP, "(() => { const a = [...document.querySelectorAll('#rows article.mine')].pop(); return a.querySelector('.pill')?.textContent === 'from an approved window' && a.querySelector('.txt').textContent === 'hello from the page'; })()"), "the door it came through stands beside the name, not in the words");
        check(p.is("document.querySelector('#said').textContent.includes('No room lead found')"), "a question nobody was rung for says so");
    }
    check(p.is("document.activeElement === document.querySelector('form[data-write] textarea')"), "the cursor stays in the box");
    check(p.is(NEWEST_IN_SIGHT), "after sending, the newest message is in sight");

    // @name: choices while typing, Enter picks.
    p.mouse("form[data-write] textarea", true);
    p.type_text("@he");
    check(p.within(STEP, "document.querySelector('.ac .on')?.textContent === '@helper'"), "@he offers helper");
    p.press("Enter", 13);
    check(p.is("document.querySelector('form[data-write] textarea').value === '@helper '"), "Enter picks the name and sends nothing");
    p.js("document.querySelector('form[data-write] textarea').value = ''; 0");

    // Reply to one message.
    let mut hovered = p.mouse("#rows article[data-id=a00000000027] .txt", false) && p.within(STEP, "document.querySelector('.reacts')?.closest('article')?.dataset.id === 'a00000000027'")
        && p.mouse("#rows article[data-id=a00000000027] .reacts button[title^=Reply]", false);
    s.append("alpha", &row(45, "seat-two", "somebody else meanwhile"));
    hovered &= p.within(STEP, "document.querySelector('#rows').textContent.includes('somebody else meanwhile')");
    check(hovered && p.is("document.querySelector('.reacts')?.closest('article')?.dataset.id === 'a00000000027'"), "Reply stays under the mouse when another message arrives");
    check(p.mouse("#rows article[data-id=a00000000027] .txt", false) && p.mouse("#rows article[data-id=a00000000027] .reacts button[title^=Reply]", true), "a message offers Reply under the mouse");
    check(p.is("document.querySelector('.replying')?.textContent.includes('seat-one')"), "the box says whom it answers");
    p.type_text("Thursday then");
    p.press("Enter", 13);
    check(p.within(STEP, "[...document.querySelectorAll('#rows article[data-id]:not(.pending)')].pop()?.textContent.includes('Thursday then')"), "the reply is in the room");
    let last = s.rows("alpha").pop().unwrap();
    check(last["reply_to"] == json!("a00000000027"), &format!("the reply is bound to its message: {last}"));

    // The answer arrives by itself, and what is being typed is not disturbed.
    p.mouse("form[data-write] textarea", true);
    p.type_text("half a thou");
    s.append("alpha", &row(50, "seat-one", "Thursday it is, thank you."));
    check(p.within(STEP, "document.querySelector('#rows').textContent.includes('Thursday it is, thank you.')"), "an agent's answer arrives without leaving the page");
    p.type_text("ght");
    check(p.is("document.querySelector('form[data-write] textarea').value === 'half a thought'"), "words half typed stay, with the cursor where it was");
    p.js("document.querySelector('form[data-write] textarea').value = ''; 0");

    // A message that cannot be sent says so and gives the words back.
    p.js("window.realFetch = fetch; window.fetch = (u, o) => o?.method === 'POST' ? Promise.reject(new TypeError('offline')) : realFetch(u, o); 0");
    p.type_text("lost words");
    p.press("Enter", 13);
    check(p.within(STEP, "document.querySelector('form[data-write] textarea').value === 'lost words' && document.querySelector('.said.bad')?.textContent"), "a failed message gives its words back and says why");
    check(!p.is("[...document.querySelectorAll('#rows article')].some(a => a.textContent.includes('lost words'))"), "a failed message does not look sent");
    p.js("window.fetch = realFetch; 0");

    // The read mark: a button that says it, and the mark on disk. An approved window may not move it, so it has no button.
    std::fs::remove_file(s.root.join("chat/beta.owner-read")).ok();
    go(&mut p, "/chat/beta");
    if window {
        check(!p.is("document.querySelector('button[data-read]')"), "an approved window offers no Mark read it would be refused");
        p.mouse("#rows article .txt", false);
        check(p.is("[...document.querySelectorAll('.reacts button')].map(b => b.textContent).join() === '👍,🎉,🔥,❤️,👀,Reply'"), "and reactions plus Reply under the mouse");
        check(p.mouse("#rows article .reacts button[title='React 👍']", true) && p.within(STEP, "document.querySelector('#rows article .rx-pill.mine')?.textContent === '👍 1'"), "a click reacts from an approved window");
    } else {
        check(p.mouse("button[data-read]", true), "a room with something new offers Mark read");
        check(p.within(STEP, "!document.querySelector('button[data-read]')"), "the button goes when the room is read");
        let mark = std::fs::read_to_string(s.root.join("chat/beta.owner-read")).unwrap_or_default();
        check(mark.contains("\"n\":1") || mark.contains("\"n\": 1"), &format!("the room is marked read on disk: {mark:?}"));
    }

    // A private lane has a box too.
    go(&mut p, &format!("/chat/{}", fleetd_chat::store::dm_room("seat-one")));
    check(p.is(IN_SIGHT) && p.mouse("form[data-write=dm] textarea", true), "a private lane has a box");
    p.type_text("just for you");
    p.press("Enter", 13);
    check(p.within(STEP, "[...document.querySelectorAll('#rows article:not(.pending)')].some(a => a.textContent.includes('just for you'))"), "the private message is in the lane");

    assert!(broken.is_empty(), "{} steps fail:\n  - {}", broken.len(), broken.join("\n  - "));
}

#[test]
fn a_reader_who_is_not_signed_in_gets_one_plain_line_and_no_box() {
    // skip-vacuity-allow: as above, the land gate's node has the browser
    let Some(mut p) = Page::launch("a_reader_who_is_not_signed_in_gets_one_plain_line_and_no_box") else { return };
    let s = estate("reader");
    // The line that offers approval is one line and its button; how it works is there, folded.
    for (w, most) in [(1440, 60), (650, 110), (390, 160)] {
        p.size(w, 900);
        p.open(&s.url("/chat/alpha"));
        let tall = p.js("document.querySelector('.signin').getBoundingClientRect().height").as_f64().unwrap();
        assert!(tall <= f64::from(most), "{w} px: the approval line is {tall} px high, over {most}");
        assert!(p.is("!document.querySelector('#hub-window details').open && document.querySelector('#hub-window details').textContent.includes('/on-you')"));
    }
    p.size(500, 900);
    p.open(&s.url("/chat"));
    let wide = p.js("['.list input[name=q]', '.items'].map(s => Math.round(document.querySelector(s).getBoundingClientRect().width))");
    assert_eq!(wide[0], wide[1], "500 px: Find is as wide as the list below it");
    for (w, h) in [(1440, 900), (390, 844)] {
        p.size(w, h);
        p.open(&s.url("/chat/alpha"));
        assert!(!p.is("document.querySelector('form[data-write], .reacts, button[data-read]')"), "{w} px: a reader gets no control that would fail");
        assert_eq!(p.js("[...document.querySelectorAll('.readonly')].map(e => e.textContent.trim())"), json!(["You can read this room. Sign in to write."]), "{w} px");
        let at = p.js("(() => { const r = document.querySelector('.readonly').getBoundingClientRect(); return [r.top >= 0, r.bottom <= innerHeight]; })()");
        assert_eq!(at, json!([true, true]), "{w} px: the line is in sight, where the box would be");
    }
}

/// Without a last room a wide window begins where somebody spoke last, not where a service did; afterwards, where they were.
#[test]
fn the_chat_opens_the_room_last_read_else_the_one_that_spoke_last() {
    // skip-vacuity-allow: as above, the land gate's node has the browser
    let Some(mut p) = Page::launch("the_chat_opens_the_room_last_read_else_the_one_that_spoke_last") else { return };
    let s = estate("begin");
    let mut late = row(59, "autoswitch", "@sam a service wrote this");
    late["ts"] = json!("2026-12-03T11:00:00Z");
    s.append("alerts", &late);
    s.append("beta", &late);
    p.size(1440, 900);
    p.open(&s.url("/chat"));
    assert!(
        p.within(STEP, "location.pathname === '/chat/alpha' && document.readyState === 'complete' && document.querySelector('#rows')"),
        "began at {}",
        p.js("location.pathname")
    );
    p.open(&s.url("/chat/beta"));
    p.open(&s.url("/chat"));
    assert!(
        p.within(STEP, "location.pathname === '/chat/beta' && document.readyState === 'complete' && document.querySelector('#rows')"),
        "went back to {}",
        p.js("location.pathname")
    );
}

/// Pictures for a person's eyes, over the fixture or a copied estate.
#[test]
fn pictures_of_the_pages_when_asked() {
    let Some(out) = std::env::var_os("CONSOLE_PICTURES").map(PathBuf::from) else { return };
    let mut p = Page::launch("pictures_of_the_pages_when_asked").expect("pictures need a browser");
    let s = match std::env::var_os("CONSOLE_PICTURES_ESTATE") {
        Some(root) => Served::over(PathBuf::from(root), true),
        None => estate("pictures"),
    };
    std::fs::create_dir_all(&out).unwrap();
    let pages = std::env::var("CONSOLE_PICTURES_PAGES").unwrap_or_else(|_| "/chat,/chat/alpha".into());
    for reader in ["out", "window", "in"] {
        if reader == "in" { s.sign_in(&mut p); }
        if reader == "window" {
            p.size(1440, 900);
            s.approve_window(&mut p, "/on-you");
            assert!(p.within(STEP, "document.querySelector('#approved-window')"));
        }
        for path in pages.split(',') {
            for (w, h) in [(1440, 900), (650, 900), (390, 844)] {
                p.size(w, h);
                p.open(&s.url(path));
                if reader == "window" { p.within(STEP, "document.querySelector('#approved-window')"); }
                p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
                let name = format!("{}-{}-{w}.png", path.trim_matches('/').replace(['/', '?', '='], "-"), reader);
                p.picture(&out.join(&name));
                let seen = p.js("(async () => ({bytes: (await (await fetch(location.href)).blob()).size, ms: Math.round(performance.getEntriesByType('navigation')[0].responseEnd - performance.getEntriesByType('navigation')[0].requestStart), side: document.documentElement.scrollWidth, articles: document.querySelectorAll('#rows article').length, in_sight: [...document.querySelectorAll('#rows article')].filter(a => { const r = a.getBoundingClientRect(); return r.height && r.bottom > 0 && r.top < innerHeight; }).length}))()");
                println!("PICTURE {name} {seen}");
            }
        }
    }
}
