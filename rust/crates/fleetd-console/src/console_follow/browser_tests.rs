//! `CONSOLE_PICTURES=<dir>` also draws the pages from 390 to 2576 px, light and dark, in `CONSOLE_PICTURES_THEME` when set; `CONSOLE_PICTURES_ESTATE=<dir>` draws them over a
//! copied estate (its `_global` and `chat`) instead of the fixture. `CONSOLE_PICTURES_BUSY=1` walks every page
//! signed in over a made-up estate as large as a real one and says of each what is wrong with it (browser_tests/busy.rs). All are set by hand; a suite run sets none.

use super::hands::{Page, STEP};
use super::*;
use crate::http::OwnerDevice;
use crate::{start_console_http, ChatPage, Console, ConsoleDoorBackend, ConsoleSettings, DecisionStore, HttpServerHandle, ListenerKind, OwnerDoor, OwnerDoorSettings};
use std::net::TcpListener;
use std::sync::Arc;

mod busy;

/// A console over `root` on its own loopback port, and an owner session on it.
struct Served {
    root: PathBuf,
    port: u16,
    session: String,
    console: Arc<Console>,
    http: HttpServerHandle,
    keep: bool,
    /// What agents' own windows ask, as seat-health's last look would read them.
    panes: Arc<std::sync::Mutex<fleetd_seats::healthtick::PaneQuestions>>,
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
        Self::over_tuned(root, keep, false)
    }

    fn over_tuned(root: PathBuf, keep: bool, tls: bool) -> Self {
        let (global, chat) = (root.join("_global"), root.join("chat"));
        for dir in [&global, &chat] { std::fs::create_dir_all(dir).unwrap(); }
        // The agents' own verb, as a resting agent answers it.
        let seats = root.join("seats");
        let panes: Arc<std::sync::Mutex<fleetd_seats::healthtick::PaneQuestions>> = Arc::default();
        let verb: crate::live::OwnerVerb = Arc::new(move |words: &[&str]| Some(match words {
            ["seat", "resume", seat] => (1, format!("fleet seat resume: REFUSED - {seat} is RESTING (/srv/x/rest.json); end the rest first; no session was started")),
            // The verb moves the record; what it prints is for a terminal, paths and all.
            ["seat", "rename", seat, new, act @ ..] => {
                if !act.is_empty() {
                    let at = |name: &str| seats.join(format!("{name}.json"));
                    let mut rec: Value = serde_json::from_str(&std::fs::read_to_string(at(seat)).unwrap()).unwrap();
                    rec["seat"] = json!(new);
                    std::fs::write(at(new), rec.to_string()).unwrap();
                    std::fs::remove_file(at(seat)).unwrap();
                }
                (0, format!("fleet seat rename {seat} {new}: {}\nchat: relabelled {seat}'s enrolled identity and roster row as {new}\nkey: {seat}'s key is bound to {new} (/srv/x/keys/{new}.json)\n  open tasks: 2\npane: no pane recorded; nothing to retitle", if act.is_empty() { "would" } else { "renamed" }))
            }
            _ => (0, String::new()),
        }));
        // The task rows, where a fixture wrote some.
        let rows = root.join("tasks.json");
        // The board that shares out helpers, where a fixture wrote one.
        let board = root.join("board.json");
        let mut live = crate::live::LiveSources::default();
        if root.join("estate.json").is_file() {
            live.op = Some(busy::op(root.clone()));
            let (global, root) = (global.clone(), root.clone());
            live.settings = Some(Arc::new(move |product: &str, look: &fleetd_store::settings::look::Look<'_>, cap: usize| fleetd_store::settings::SettingsDuty::new_at(&global, &root).console_read(product, look, cap)));
        } else if board.is_file() {
            live.op = Some(Arc::new(move |_: &str, _: Map<String, Value>| Ok(json!({"rc": 0, "notes": [], "lines": [std::fs::read_to_string(&board).map_err(|e| e.to_string())?]}))));
        }
        let mut store = DecisionStore::new(global.clone(), chat.clone(), root.clone()).with_seat_verb(verb)
            .with_pane_questions({ let panes = Arc::clone(&panes); Arc::new(move || Ok(panes.lock().unwrap().clone())) })
            // One chosen leaves the window, as the seats duty has it.
            .with_pane_choose({ let panes = Arc::clone(&panes); Arc::new(move |seat: &str, id: &str, choice: &str| {
                let mut panes = panes.lock().unwrap();
                let at = panes.waiting.iter().position(|q| q.seat == seat && q.id() == id).ok_or("The question has changed. Nothing was chosen.")?;
                panes.waiting.remove(at);
                Ok(format!("{seat} has your answer: {choice}."))
            }) });
        if rows.is_file() {
            store = store.with_tasks(Arc::new(move || std::fs::read_to_string(&rows).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))));
        }
        let decisions = Arc::new(store);
        let backend = Arc::new(ConsoleDoorBackend::new(Arc::clone(&decisions)));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Over the made-up estate the door is said to stand, so that Work draws his list with its two presses.
        let door = OwnerDoorSettings { state_root: root.clone(), console_port: port, port: if root.join("estate.json").exists() { port } else { 0 }, ..Default::default() };
        let door = Arc::new(OwnerDoor::new_unpublished(door, backend.clone()).unwrap());
        let session = door.mint_session().unwrap();
        let policy = json!({"console.tailnet_bind": peer_ip(1).to_string(), "console.tailnet_peers": [peer_ip(1).to_string(), peer_ip(5).to_string()],
            "console.tls": tls, "console.owner_devices": ["sam@example.invalid/phone"], "console.worker_devices": ["build/worker"]});
        let policy = policy.as_object().unwrap().clone();
        let mut settings = ConsoleSettings { port, stream_hold_s: 86_400, node_history_dir: root.join("history").to_string_lossy().into_owned(), ..Default::default() };
        settings.apply_overrides(&policy);
        let console = Console::try_new(root.clone(), settings, Some("tok".into()), door, backend).unwrap()
            .with_owner_device_lookup(Arc::new(move |peer| {
                if peer.ip() != peer_ip(5) { return None; }
                OwnerDevice::verified(&policy, &std::collections::BTreeSet::from(["build".to_owned()]),
                    ("sam@example.invalid".into(), "phone".into(), "sams-phone.example.invalid".into()))
            }))
            .with_global_root(global.clone())
            .with_decisions(decisions)
            .with_live(live)
            // The menu's messages line stands only where a push hub is mounted: the toy has one of its own.
            .with_push(Some(crate::push::PushHub::open(&root, &global).unwrap()));
        let console = match (root.join("estate.json").is_file(), root.join("tasks.json")) { (true, rows) => console.with_tasks(Arc::new(move || serde_json::from_slice(&fleetd_infra::fs::read_regular(&rows).map_err(|e| e.to_string())?).map_err(|e| e.to_string()))), _ => console };
        let console = console
            .with_chat(Arc::new(ChatPage::with_settings_root(&chat, &root, &global)))
            .with_tailnet_name(HUB.into());
        let console = Arc::new(console);
        let http = start_console_http(listener, Arc::clone(&console), ListenerKind::Loopback).unwrap();
        Self { root, port, session, console, http, keep, panes, stop: Arc::default() }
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

    /// Two things make it a real device and not a nobody. The value is the bare token, not the `fleet_owner=<token>` pair
    /// [`Self::device_cookie`] returns for a raw `Cookie:` header: CDP takes the name separately, and a pair here made the
    /// console read `fleet_owner=fleet_owner=<token>` and renew nothing. And the cookie stands on the device door's address,
    /// because a device is looked up only on the tailnet listener (`http.rs`), never on the loopback one.
    fn sign_in_as_device(&self, page: &mut Page) {
        let token = self.device_cookie().split_once('=').map(|(_, token)| token.to_owned()).unwrap_or_default();
        page.call("Network.setCookie", json!({"name": "fleet_owner", "value": token, "url": self.at(Door::Device, "/")}));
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

/// The person's settings on disk, his devices among them: a window is asked against them at each use.
fn sams_settings(window_ttl_s: u64) -> String {
    json!({"chat.owner_names": ["sam"], "console.window_ttl_s": window_ttl_s, "console.owner_devices": ["sam@example.invalid/phone"], "console.worker_devices": ["build/worker"]}).to_string()
}

fn new_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("console-browser-{tag}-{}-{}", std::process::id(), CDP_PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(root.join("_global")).unwrap();
    root
}

/// Everything On You can hold, made up: a question with its options, an errand, two task rows marked `waits:owner` (one
/// late, one that says in its next step what he should do) and an ask that does not say what to do.
fn waiting(root: &Path) {
    let now = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
    let at = |secs: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(now + secs, 0).unwrap().format_utc_seconds();
    let card = json!({"id": "c1", "ts": at(-7_200), "kind": "decision", "title": "Which day do we move the website?",
        "context": "The new server is ready. The site is off for about ten minutes while it moves, and both days are free.",
        "options": [{"key": "thu", "label": "Thursday", "consequence": "Leaves Friday to put anything right.", "recommended": true},
            {"key": "fri", "label": "Friday", "consequence": "One more day to prepare, none to repair.", "recommended": false}],
        "asker": "website-lead", "refs": [], "source": "cli", "status": "open", "verdict": null, "comments": [], "rev": 1, "revisions": [],
        "owner_pushed_ts": at(-7_200), "last_updated": at(-7_200), "rev_ts": at(-7_200)});
    let ask = |id: &str, words: &str, more: Value| {
        let mut row = json!({"id": id, "ts": at(-18_000), "ask": words, "source": "backup-helper", "seat": "backup-helper", "needs": "him", "hold_kind": "owner-input",
            "status": "open", "done_ref": null, "report_ref": null, "last_updated": at(-18_000)});
        row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        row
    };
    let asks = [
        ask("a1", "The nightly copy has no room left on the old disk.", json!({"do": "Plug in the new backup disk", "where": "the computer in the kitchen, any free port", "takes": "about 5 minutes", "due": at(93_600)})),
        ask("a2", "The laptop gets its old name back.", json!({})),
    ];
    let tasks = json!([
        {"id": "task/24801", "state": "open", "owner": "billing-lead", "title": "Renew the domain example.org before it runs out", "labels": ["waits:owner"], "due": now - 86_400,
            "created": now - 400_000, "label_update": {"added": ["waits:owner"], "at": now - 180_000}, "next": "Pay the renewal at the registrar, or say that we let it go."},
        {"id": "task/24802", "state": "active", "owner": "photo-helper", "title": "Pick the cover photo for the spring album", "labels": ["waits:owner"], "due": now + 260_000,
            "created": now - 90_000, "label_update": {"added": ["waits:owner"], "at": now - 80_000}, "next": "Look at the three photos in the album and say which one goes on the cover."},
        {"id": "task/24803", "state": "active", "owner": "website-lead", "title": "Make the front page load faster", "labels": ["owner-ask"], "due": now + 400_000, "created": now - 90_000, "next": "website-lead measures it again"},
    ]);
    let global = root.join("_global");
    std::fs::write(global.join("owner-decisions.jsonl"), format!("{card}\n")).unwrap();
    std::fs::write(global.join("owner-asks.jsonl"), asks.map(|r| format!("{r}\n")).concat()).unwrap();
    std::fs::create_dir_all(global.join(".state")).unwrap();
    std::fs::write(global.join(".state/owner-words.jsonl"), "").unwrap();
    std::fs::write(root.join("tasks.json"), tasks.to_string()).unwrap();
}

/// A busy room: forty rows of agents, long ones among them, and a run of automatic ones.
fn estate(tag: &str) -> Served { estate_over(new_root(tag)) }

fn estate_over(root: PathBuf) -> Served { estate_tuned(root, false) }

fn estate_tls(tag: &str) -> Served { estate_tuned(new_root(tag), true) }

fn estate_tuned(root: PathBuf, tls: bool) -> Served {
    std::fs::create_dir_all(root.join("chat/dm")).unwrap();
    // The longest time he may set for a window: past what one browser timer holds (about 24.8 days).
    std::fs::write(root.join("_global/settings.json"), sams_settings(2_592_000)).unwrap();
    std::fs::write(root.join("chat/.roster.json"), json!({"seat-one": {"last_seen": 1.0}, "seat-two": {"last_seen": 1.0}, "helper": {"last_seen": 1.0}}).to_string()).unwrap();
    let served = Served::over_tuned(root, false, tls);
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

/// An open chat page holds a stream. Stopping the console ends it, and a reader who left gives its place back.
#[test]
fn an_open_chat_page_never_holds_up_a_restart_nor_keeps_its_place_after_leaving() {
    let s = estate("stream");
    let open = || {
        let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
        c.set_read_timeout(Some(STEP)).unwrap();
        write!(c, "GET /chat/alpha?stream=1 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept-Encoding: gzip, deflate\r\nCookie: fleet_owner={}\r\n\r\n", s.port, s.session).unwrap();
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
    // A reader who left is only noticed when its next quiet beat write fails (STREAM_BEAT in http.rs),
    // and a HEAD probe holds no stream of its own to fail, so ask again until a place frees rather than racing
    // the second beat. Two steps cover two beats plus slack; a refusal past that is the bug this guards.
    let deadline = Instant::now() + STEP * 2;
    let knock = || {
        let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
        c.set_read_timeout(Some(STEP)).unwrap();
        write!(c, "HEAD /chat/alpha?stream=1 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nCookie: fleet_owner={}\r\n\r\n", s.port, s.session).unwrap();
        let mut said = [0u8; 12];
        c.read_exact(&mut said).unwrap();
        said == *b"HTTP/1.1 200"
    };
    let mut free = knock();
    while !free && Instant::now() < deadline {
        std::thread::yield_now();
        free = knock();
    }
    assert!(free, "readers who left still hold every place");
    // A stream here lasts a day, so stopping comes back only because it ends the streams that are open.
    s.http.stop();
    let left = held.read_to_end(&mut Vec::new());
    assert!(left.is_ok(), "the open page's stream was ended, not cut: {left:?}");
}

const IN_SIGHT: &str = "(() => { const t = document.querySelector('form[data-write] textarea'); if (!t) return false; const r = t.getBoundingClientRect(); return r.height > 0 && r.top >= 0 && r.bottom <= innerHeight && r.left >= 0 && r.right <= innerWidth; })()";
/// The page sets its place in the frame it draws (console_chat.js: its size watcher), so a look between two frames can find
/// the rows already longer and the place not yet moved: ask with `within`, never `is`.
const NEWEST_IN_SIGHT: &str = "(() => { const a = [...document.querySelectorAll('#rows article')].pop(); if (!a) return false; const r = a.getBoundingClientRect(), b = document.querySelector('form[data-write]')?.getBoundingClientRect(); return r.bottom > 0 && r.bottom <= (b ? b.top : innerHeight) + 1; })()";

#[test]
fn a_signed_in_person_holds_a_conversation_on_the_chat_page() {
    // skip-vacuity-allow: only outside fab; in a fab job launch() fails on a box without the browser and names --require browser
    let Some(mut p) = Page::launch("a_signed_in_person_holds_a_conversation_on_the_chat_page") else { return };
    let s = estate("talk");
    s.sign_in(&mut p);
    conversation(p, &s, Door::Owner);
}

// danger: lost-data: an unanswered message from yesterday leaves today's Send without protection against a lost reply.
#[test]
fn a_send_after_an_expired_key_can_be_retried_once() {
    // skip-vacuity-allow: only outside fab; Page::launch fails in fab without the browser.
    let Some(mut p) = Page::launch("a_send_after_an_expired_key_can_be_retried_once") else { return };
    let s = estate("retry-hour");
    s.sign_in(&mut p);
    p.open(&s.at(Door::Owner, "/chat/alpha"));
    assert!(p.within(STEP, IN_SIGHT));
    // Lose the answer, not the write. The second press should find the same row on disk.
    p.js(r#"localStorage['fleet.once.'+location.pathname]=JSON.stringify(['tea again',null,(Date.now()-3660000)+'0.5']);
        const netSend=fetch; window.fetch=async(u,o)=>{
          const r=await netSend(u,o);
          if(o?.method==='POST' && String(u).endsWith('/chat') && r.ok){window.fetch=netSend; throw Error('lost reply')}
          return r
        }; 0"#);
    assert!(p.mouse("form[data-write] textarea", true));
    p.type_text("tea again");
    p.press("Enter", 13);
    assert!(p.within(STEP, "fetch===netSend && document.querySelector('form.post textarea').value==='tea again'"));
    let sent = || s.rows("alpha").iter().filter(|r| r["text"] == "tea again").count();
    assert_eq!(sent(), 1);
    p.press("Enter", 13);
    assert!(p.within(STEP, "!localStorage['fleet.once.'+location.pathname] && !document.querySelector('form.post textarea').value"));
    assert_eq!(sent(), 1, "the immediate retry wrote the same words twice");
    // A cancelled reply is not a retry, even if the words are identical.
    p.js("localStorage['fleet.once.'+location.pathname]=JSON.stringify(['tea again','a00000000027',Date.now()+'0.5']); 0");
    p.press("Escape", 27);
    p.type_text("tea again");
    p.press("Enter", 13);
    assert!(p.within(STEP, "!localStorage['fleet.once.'+location.pathname]"));
    assert_eq!(sent(), 2);
    assert!(s.rows("alpha").last().unwrap()["reply_to"].is_null());
}

/// The tab drawn on the hub has no session of its own; one approval from the person's device gives it the same box.
#[test]
fn a_hub_window_approved_once_holds_the_same_conversation() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_hub_window_approved_once_holds_the_same_conversation") else { return };
    let s = estate("window");
    p.size(1440, 900);
    s.approve_window(&mut p, "/chat/alpha");
    assert!(p.within(STEP, IN_SIGHT), "the box is in sight once the window is approved, without a reload");
    conversation(p, &s, Door::Window);
}

/// "Until I sign out" as a person meets it: he closes the tab and comes back; a new tab, which an agent may as well have
/// opened, only reads until its button is pressed; his Sign out, or End on the phone, is the end in every tab.
#[test]
fn a_window_lasts_until_he_signs_out_and_a_new_tab_waits_for_a_press() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_window_lasts_until_he_signs_out_and_a_new_tab_waits_for_a_press") else { return };
    let s = estate("until-sign-out");
    std::fs::write(s.root.join("_global/settings.json"), sams_settings(0)).unwrap();
    const BOX: &str = "document.querySelector('#approved-window') && document.querySelector('form[data-write] textarea')";
    const OFFER: &str = "document.readyState === 'complete' && document.querySelector('#use-window')?.offsetParent && !document.querySelector('#ask-window').offsetParent && !document.querySelector('#check-window').offsetParent";
    const EMPTY: &str = "!sessionStorage['fleet.approved.window'] && !localStorage['fleet.approved.window']";
    const ASKS: &str = "document.readyState === 'complete' && document.querySelector('#ask-window')?.offsetParent && !document.querySelector('#use-window').offsetParent";
    let said = "document.querySelector('#hub-window p').textContent";
    p.size(1440, 900);
    s.approve_window(&mut p, "/chat/alpha");
    assert!(p.within(STEP, BOX), "the box is there once approved");
    let line = p.js("document.querySelector('#approved-window').innerText.replace(/\\s+/g, ' ').trim()");
    assert!(line.as_str().unwrap().starts_with("You can write here until you sign out. Sign out"), "{line}");

    // He closes the tab and opens the console again: every page reads only, and offers the one press.
    p.another_tab();
    for path in ["/on-you", "/chat/alpha"] {
        p.open(&s.url(path));
        assert!(p.within(STEP, OFFER), "{path}: one button: {}", p.js("document.body.innerText"));
        assert_eq!(p.js(said), json!("You approved a window in this browser. This tab only reads until you press the button."));
        assert_eq!(p.js("document.querySelector('#use-window').textContent"), json!("Use my approved window here"));
        assert!(p.is("!sessionStorage['fleet.approved.window'] && !document.body.dataset.key && !document.querySelector('form[data-write] textarea')"), "{path}: it takes nothing up by itself");
    }
    let told = s.rows("alpha").len();
    assert!(p.mouse("#use-window", true) && p.within(STEP, BOX), "the press takes it up: {}", p.js("document.body.innerText"));
    p.mouse("form[data-write] textarea", true);
    p.type_text("back again");
    p.press("Enter", 13);
    assert!(p.within(STEP, "[...document.querySelectorAll('#rows article[data-id]:not(.pending)')].some(a => a.textContent.includes('back again'))"));
    assert!(s.rows("alpha").len() == told + 1 && s.rows("alpha").pop().unwrap()["origin"] == json!("approved-window"));

    // A server that does not answer ends nothing.
    p.js("window.realFetch = fetch; window.fetch = () => Promise.reject(new TypeError('offline')); win.refresh()");
    assert_eq!(p.js("document.querySelector('#approved-window [role=status]').textContent"), json!("Could not confirm approval. Try again."));
    assert!(p.mouse("#end-window", true) && p.within(STEP, "document.querySelector('#approved-window [role=status]').textContent === 'Could not sign out. Try again, or end it on your phone.'"));
    p.js("win.refresh()"); // a new line in the room while he reads why
    assert_eq!(p.js("document.querySelector('#approved-window [role=status]').textContent"), json!("Could not sign out. Try again, or end it on your phone."));
    assert!(p.is("sessionStorage['fleet.approved.window'] && localStorage['fleet.approved.window'] === sessionStorage['fleet.approved.window']"));
    p.js("window.fetch = realFetch; win.refresh()"); // and one that the server answers
    assert_eq!(p.js("document.querySelector('#approved-window [role=status]').textContent"), json!("Could not sign out. Try again, or end it on your phone."));

    // Sign out: gone from this tab, the browser and the server, at once.
    assert!(p.mouse("#end-window", true) && p.within(STEP, ASKS), "after Sign out it can ask again: {}", p.js("document.body.innerText"));
    assert!(p.is(EMPTY));
    let head = format!("Cookie: {}\r\nX-Fleet-Page: tok\r\n", s.device_cookie());
    let phone = |path: &str, body: Value| -> Value { serde_json::from_str(s.device(path, &head, &body.to_string()).split_once("\r\n\r\n").unwrap().1).unwrap() };
    assert_eq!(phone("/api/window/list", json!({}))["active"], json!([]));

    // End on the phone, while no tab is open: the button says so, and the token leaves the browser.
    s.approve_window(&mut p, "/chat/alpha");
    assert!(p.within(STEP, BOX));
    p.another_tab();
    phone("/api/window/end", json!({"id": phone("/api/window/list", json!({}))["active"][0]["id"]}));
    p.open(&s.url("/chat/alpha"));
    assert!(p.within(STEP, OFFER) && p.mouse("#use-window", true) && p.within(STEP, ASKS));
    assert_eq!(p.js(said), json!("Approval ended, expired or declined."));
    assert!(p.is(EMPTY));
}

/// The phone's list: every approved window with its own End, and a ninth refused in words beside them.
#[test]
fn his_phone_lists_every_approved_window_and_ends_the_one_he_presses() {
    // skip-vacuity-allow: as above, never in a fab job
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    let Some(mut p) = Page::launch_with("his_phone_lists_every_approved_window_and_ends_the_one_he_presses", &[&rule]) else { return };
    let s = estate("window-list");
    std::fs::write(s.root.join("_global/settings.json"), sams_settings(0)).unwrap();
    assert!(s.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", s.port);
    p.size(390, 844);
    p.open(&s.at(Door::Device, "/on-you"));
    assert!(p.mouse("#owner-device-sign-in", true) && p.within(STEP, "document.readyState === 'complete' && document.querySelector('#device-windows')"));
    p.js("(document.querySelector('#device-windows summary').click(), 0)");
    const ROWS: &str = "[...document.querySelectorAll('#device-windows [role=status] p')]";
    for n in 0..9 {
        let at = format!("127.0.0.1:{}", s.port);
        let raw = format!("POST /api/window/request HTTP/1.1\r\nHost: {at}\r\nOrigin: http://{at}\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/json\r\nX-Fleet-Window: request\r\nContent-Length: 2\r\n\r\n{{}}");
        let mut wire = Wire(std::io::Cursor::new(raw.into_bytes()), Vec::new());
        s.console.handle_peer(&mut wire, (std::net::Ipv4Addr::LOCALHOST, 42_000).into(), ListenerKind::Loopback).unwrap();
        assert!(p.mouse("#refresh-windows", true) && p.within(STEP, &format!("{ROWS}[0]?.textContent.startsWith('Code: ')")), "request {n} is shown: {}", p.js("document.querySelector('#device-windows').innerText"));
        assert!(p.mouse("#device-windows [role=status] p button", true));
        let ended = if n < 8 { format!("{ROWS}.length === {} && !{ROWS}[0].textContent.startsWith('Code')", n + 1) }
            else { "document.querySelector('#device-windows [role=status]').textContent.startsWith('8 windows are approved already. End one first, then approve this one.')".to_owned() };
        assert!(p.within(STEP, &ended), "approval {n}: {}", p.js("document.querySelector('#device-windows').innerText"));
    }
    assert!(p.is(&format!("{ROWS}.length === 9 && {ROWS}.slice(1).every(r => /^Approved .*\\d.* · .* · until you sign out End$/.test(r.textContent) && r.querySelectorAll('button').length === 1)")), "{}", p.js("document.querySelector('#device-windows').innerText"));
    assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "the list fits a phone");
    both_ways(&mut p, "window-list");
    p.size(390, 844);
    p.js(&format!("({ROWS}[3].querySelector('button').click(), 0)"));
    assert!(p.within(STEP, &format!("{ROWS}.length === 8 && {ROWS}[0].textContent.startsWith('Code: ')")), "one is ended and the request still waits");

    // The choice on Choices, pressed where it stands.
    p.open(&s.at(Door::Device, "/choices"));
    const CHOICE: &str = "document.querySelector('[data-choice=\"console.window_ttl_s\"]')";
    let pressed = format!("{CHOICE}.querySelector('[aria-pressed=true]').textContent");
    assert_eq!(p.js(&pressed), json!("Until I sign out"));
    both_ways(&mut p, "window-length");
    p.size(390, 844);
    assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "the choice fits a phone");
    assert!(p.mouse("[data-choice='console.window_ttl_s'] button[value='604800']", true) && p.within(STEP, &format!("{pressed} === '7 days'")), "{}", p.js(&format!("{CHOICE}.innerText")));
    assert!(p.is(&format!("{CHOICE}.querySelector('p').textContent.startsWith('A window you approve can write for 7 days.')")), "{}", p.js(&format!("{CHOICE}.innerText")));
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
    // skip-vacuity-allow: as above, never in a fab job
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    let Some(mut p) = Page::launch_with("his_own_device_holds_the_same_conversation_over_the_tailnet", &[&rule]) else { return };
    let s = estate("device");
    assert!(s.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", s.port);
    p.size(1440, 900);
    p.open(&s.at(Door::Device, "/chat/alpha"));
    assert!(p.is("!document.querySelector('form[data-write] textarea')"), "before the press his device only reads");
    assert!(p.mouse("#owner-device-sign-in", true), "the page offers Sign in on this device");
    assert!(p.within(STEP, "document.readyState === 'complete' && document.querySelector('form[data-write] textarea')"), "after the press the room has the box");
    p.size(390, 844);
    p.open(&s.at(Door::Device, "/settings#messages"));
    assert!(p.within(STEP, "document.querySelector('#messages[open] #push[data-push-key] button')"), "the address opens the line of a signed-in device");
    assert!(p.mouse("#messages > summary", true) && p.within(STEP, "!document.querySelector('#messages').open"), "a press closes it");
    p.size(1440, 900);
    p.open(&s.url("/chat/alpha"));
    p.js(&format!("(location.href = '{}', 0)", s.at(Door::Device, "/chat/alpha")));
    assert!(p.within(STEP, &format!("location.hostname === '{HUB}' && document.readyState === 'complete'")));
    assert!(p.is("!document.querySelector('#owner-device-sign-in')"), "opened from elsewhere, his device is still signed in");
    conversation(p, &s, Door::Device);
    assert!(s.receipts().iter().any(|r| r == &("/api/owner/chat".to_owned(), 200, "sam@example.invalid/phone".to_owned())), "every message names his device: {:?}", s.receipts());
}

#[test]
fn the_messages_switch_takes_a_press_for_a_device_signed_in_from_the_start() {
    // skip-vacuity-allow: as above, never in a fab job
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    let Some(mut p) = Page::launch_with("the_messages_switch_takes_a_press_for_a_device_signed_in_from_the_start", &[&rule]) else { return };
    let s = estate("device-from-start");
    assert!(s.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", s.port);
    p.size(390, 844);
    s.sign_in_as_device(&mut p);
    p.open(&s.at(Door::Device, "/settings#messages"));
    assert!(p.is("!document.querySelector('#owner-device-sign-in')"), "his device is signed in from the start, with no press to make: {}", p.js("document.querySelector('main').textContent"));
    assert!(p.within(STEP, "document.querySelector('#messages[open] #push[data-push-key] button')"), "the messages line of a signed-in device stands open: {}", p.js("document.querySelector('main').textContent"));
    assert!(p.mouse("#messages > summary", true) && p.within(STEP, "!document.querySelector('#messages').open"), "the press closes it");
    assert!(p.mouse("#messages > summary", true) && p.within(STEP, "document.querySelector('#messages[open]')"), "and the press again opens it");
}

/// What a person on a slow phone sees: every frame the room draws shows its newest message, also while the page is still at
/// work. The dates that settle after the page's first scroll make the rows longer, and a look before the first frame fails
/// there (job_309bbbf70f4b9a8550a16e33); no frame ever shows it.
#[test]
fn a_slow_phone_never_draws_a_room_without_its_newest_message() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_slow_phone_never_draws_a_room_without_its_newest_message") else { return };
    let s = estate("slow-phone");
    s.sign_in(&mut p);
    p.size(390, 844);
    p.call("Emulation.setCPUThrottlingRate", json!({"rate": 20}));
    // A message posted from a frame is read after that frame is drawn.
    let look = format!("addEventListener('DOMContentLoaded', () => {{ window.drawn = []; const c = new MessageChannel(); \
        c.port1.onmessage = () => {{ drawn.push({NEWEST_IN_SIGHT}); if (drawn.length < 12) next(); }}; \
        const next = () => requestAnimationFrame(() => c.port2.postMessage(0)); next(); }})");
    p.call("Page.addScriptToEvaluateOnNewDocument", json!({"source": look}));
    p.open(&s.at(Door::Owner, "/chat/alpha"));
    assert!(p.within(STEP, "window.drawn?.length >= 12"), "the page draws");
    assert_eq!(p.js("drawn"), json!([true, true, true, true, true, true, true, true, true, true, true, true]), "each frame drawn shows the newest message");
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

    for (w, h) in [(2576, 1200), (1920, 1080), (1440, 900), (1100, 900), (760, 900), (650, 900), (390, 844)] {
        p.size(w, h);
        go(&mut p, "/chat/alpha");
        check(p.is(IN_SIGHT), &format!("{w} px: the box is in sight when the room opens"));
        check(p.within(STEP, NEWEST_IN_SIGHT), &format!("{w} px: the newest message is in sight, above the box"));
        check(p.is("document.documentElement.scrollWidth <= innerWidth"), &format!("{w} px: nothing sideways"));
        if w >= 1500 {
            check(p.within(STEP, "document.querySelector('#rows article.long') && !document.querySelector('#rows .long:not(.open)')"), &format!("{w} px: long messages stand whole while there is room"));
            check(p.mouse(".side a[data-to=a00000000027]", true) && p.within(STEP, "document.querySelector('article.flash')?.dataset.id === 'a00000000027'"), &format!("{w} px: the ask beside the room leads to its message"));
            p.js("(document.querySelector('.jump').click(), 0)");
        }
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
    check(p.is("(() => { const t = [...document.querySelectorAll('#rows time')].map(t => t.textContent); return t.length && t.every(w => w.split('Dec').length === 2); })()"), "a message of another day says its date once");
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
    // He had scrolled up, and the box grows before the page has drawn the row he sent, as on a slow computer.
    check(p.within(STEP, "(document.querySelector('#rows').scrollTop = 0, !document.querySelector('.jump').hidden)"), "scrolled up, Latest shows");
    p.js("addEventListener('submit', () => document.querySelector('#said').style.paddingTop = '90px', {once: true}); 0");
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
    check(p.within(STEP, NEWEST_IN_SIGHT), "after sending, the newest message is in sight");

    // @name: choices while typing, Enter picks.
    p.mouse("form[data-write] textarea", true);
    p.type_text("@he");
    check(p.within(STEP, "document.querySelector('.ac .on')?.textContent === '@helper'"), "@he offers helper");
    p.press("Enter", 13);
    check(p.is("document.querySelector('form[data-write] textarea').value === '@helper '"), "Enter picks the name and sends nothing");
    p.js("document.querySelector('form[data-write] textarea').value = ''; 0");

    // A finger on a message's words meets those words. The page once moved under it: the first touch read the room, the line
    // with Mark read left while the finger was down, and the tap met the next row. A second tap there sent a reaction.
    if !window {
        s.append("alpha", &row(44, "seat-two", "@sam one more thing for the reader"));
        // So narrow that the marks take a line of their own in any node's font.
        p.size(320, 844);
        p.call("Emulation.setTouchEmulationEnabled", json!({"enabled": true}));
        go(&mut p, "/chat/alpha");
        check(p.is("document.querySelector('button[data-read]')"), "the room has something unread before the tap");
        p.js("window.met = null; addEventListener('click', e => window.met = e.target.closest('article')?.dataset.id ?? 'no row', true); document.querySelector('#rows article[data-id=a00000000027] .txt').scrollIntoView({block: 'center'}); 0");
        let at = p.js("(() => { const r = document.querySelector('#rows article[data-id=a00000000027] .txt').getBoundingClientRect(); return [r.x + 20, r.y + 8]; })()");
        let rows = s.rows("alpha").len();
        p.call("Input.dispatchTouchEvent", json!({"type": "touchStart", "touchPoints": [{"x": at[0], "y": at[1]}]}));
        // A slow finger: up only once the marks are gone, or after a second if they wait for the tap.
        let moved = p.within(Duration::from_secs(1), "!document.querySelector('button[data-read]')");
        check(!moved, "nothing leaves the page under a finger that is still down");
        p.call("Input.dispatchTouchEvent", json!({"type": "touchEnd", "touchPoints": []}));
        check(p.within(STEP, "window.met") && p.js("window.met") == json!("a00000000027"), &format!("a tap meets the row it was put on: {}", p.js("window.met")));
        check(p.within(STEP, "!document.querySelector('button[data-read]')"), "the tap reads the room");
        check(s.rows("alpha").len() == rows && p.is("!document.querySelector('#rows .reacts')"), "a tap on a message's words brings no reaction");
        p.call("Emulation.setTouchEmulationEnabled", json!({"enabled": false}));
        p.size(1440, 900);
        go(&mut p, "/chat/alpha");
    }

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
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_reader_who_is_not_signed_in_gets_one_plain_line_and_no_box") else { return };
    let s = estate("reader");
    // The line that offers approval is one line and its button; how it works is there, folded.
    for (w, most) in [(1440, 60), (650, 60), (390, 60)] {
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
        assert_eq!(p.js("[...document.querySelectorAll('.readonly')].map(e => e.textContent.trim())"), json!(["Sign in to read this room and write in it."]), "{w} px");
        let at = p.js("(() => { const r = document.querySelector('.readonly').getBoundingClientRect(); return [r.top >= 0, r.bottom <= innerHeight]; })()");
        assert_eq!(at, json!([true, true]), "{w} px: the line is in sight, where the box would be");
    }
}

/// Without a last room a wide window begins where somebody spoke last, not where a service did; afterwards, where they were.
#[test]
fn the_chat_opens_the_room_last_read_else_the_one_that_spoke_last() {
    // skip-vacuity-allow: as above, never in a fab job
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
    // His last room opens whichever tab it is on; one that is gone is forgotten, not opened for ever.
    let mut old = row(60, "seat-one", "a word in a meld");
    old["ts"] = json!("2026-12-03T09:00:00Z");
    s.append("meld-last", &old);
    p.open(&s.url("/chat/meld-last"));
    p.open(&s.url("/chat"));
    assert!(p.within(STEP, "location.pathname === '/chat/meld-last' && document.querySelector('#rows')"), "a meld read last: {}", p.js("location.pathname"));
    std::fs::remove_file(s.root.join("chat/meld-last.jsonl")).unwrap();
    p.js("void location.assign('/chat')");
    assert!(p.within(STEP, "location.pathname === '/chat/meld-last' && document.readyState === 'complete' && document.querySelector('.notice.warn')"), "{}", p.js("location.pathname"));
    p.open(&s.url("/chat"));
    assert!(p.within(STEP, "location.pathname === '/chat/alpha' && document.querySelector('#rows')"), "a gone room is forgotten: {}", p.js("location.pathname"));
}

#[test]
fn the_signing_page_answers_on_one_screen() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("the_signing_page_answers_on_one_screen") else { return };
    let s = estate("signing");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let seat = |name: &str, rc: i64, check: &str, calls: usize| {
        let newest: Vec<Value> = (0..calls.min(8)).map(|i| json!({"seq": 900 - i, "t": now - 40.0 * i as f64, "tool": "Bash", "kind": "command", "failed": false, "text": "make test ".repeat(16)})).collect();
        json!({"seat": name, "box": name, "rc": rc, "begins": now - 9e5, "status": {"check": check, "entries": 40, "witnessed_seq": 40, "witnessed_at": now - 60.0},
            "digest": {"calls": calls, "results": calls, "first": 1, "last": 900, "kinds": {"command": calls}, "failed": [], "touching_secrets": [], "worth": [], "jobs": [], "newest": newest}})
    };
    let facts = json!({"signing_snapshot": true,
        "seats": {"state": "ok", "proxied": 55, "read_at": now - 240.0, "rows": [
            seat("seat-with-a-rather-long-name-one", 0, "entries 1-40 self-signed only", 1_108), seat("seat-with-a-rather-long-name-two", 0, "entries 1-40 self-signed only", 2_333),
            seat("seat-with-a-rather-long-name-three", 3, "UNKNOWN: the log could not be proved within the status byte budget (notary.prefix_hash_bytes); use --audit", 0)]},
        "identity": {"mode": "report", "seats_enrolled": 14, "proved": 44, "refused": {}}, "transport": {"lines": ["census"], "notes": []}, "chat": {"rows": 128},
        "chain": {"state": "ok", "verified": true, "count": 0, "newest": now - 20.0 * 86_400.0, "records": []}, "events": {"state": "ok", "rows": []}});
    std::fs::create_dir_all(s.root.join("_global/.state")).unwrap();
    std::fs::write(s.root.join("_global/.state/attest-chain.jsonl"), format!("{facts}\n")).unwrap();
    s.sign_in(&mut p);
    let bottom = |p: &mut Page, what: &str| p.js(&format!("Math.round(document.querySelector('{what}').getBoundingClientRect().bottom)")).as_i64().unwrap_or(i64::MAX);
    p.call("Emulation.setTimezoneOverride", json!({"timezoneId": "America/Los_Angeles"}));
    p.size(390, 844);
    p.open(&s.url("/signing"));
    assert!(p.is("!document.querySelector('.verdict').open && document.querySelector('.verdict').getBoundingClientRect().height <= 44"), "the warning is one short line, its reasons folded: {}", p.js("(() => { const v = document.querySelector('.verdict'); return [v.open, v.getBoundingClientRect().height, v.outerHTML.slice(0, 300)]; })()"));
    for what in [".verdict", ".headline", ".feed li"] {
        let at = bottom(&mut p, what);
        assert!(at <= 844, "390 px: {what} ends at {at}, below the first screen");
    }
    for tab in ["", "?tab=agents", "?tab=proves", "?tab=keys", "?tab=rules", "?tab=log"] {
        p.open(&s.url(&format!("/signing{tab}")));
        assert_eq!(p.js("document.documentElement.scrollWidth"), json!(390), "390 px: {tab} runs off the side");
    }
    p.size(1440, 900);
    p.open(&s.url("/signing"));
    assert!(p.is("document.querySelector('.feed time').textContent.includes(new Date(document.querySelector('.feed time').dateTime).toLocaleTimeString([], {hour: 'numeric', minute: '2-digit'}))"), "a time is the reader's own clock");
    let tall = p.js("document.documentElement.scrollHeight").as_i64().unwrap();
    assert!(tall <= 900, "1440 px: the first tab is {tall} px high, over one screen");
    assert_eq!(p.js("document.querySelectorAll('.feed li').length"), json!(8));
    assert!(p.mouse(".feed summary", true) && p.is("document.querySelector('.feed details').open"), "a line opens to the recorded text");
    // Every time is on the reader's one clock with no zone word; one from another day keeps its date.
    p.open(&s.url("/signing?tab=rules"));
    let times = p.js("[...document.querySelectorAll('main time, .asof time')].map(t => t.textContent)");
    assert!(times.as_array().unwrap().iter().all(|t| t.as_str().unwrap().ends_with("AM") || t.as_str().unwrap().ends_with("PM")), "one form for every time: {times}");
    assert!(p.is("/^[A-Z][a-z]{2} \\d+/.test(document.querySelector('#chain time').textContent)"), "a time weeks ago says its day: {}", p.js("document.querySelector('#chain time').textContent"));
}

/// Every table sorts by a press on its column's name and its heading folds what stands under it, the fold kept for the
/// next visit; on a phone a row is a card of its first two cells until it is pressed.
#[test]
fn a_table_sorts_by_a_press_on_its_column_and_its_heading_folds_it() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_table_sorts_by_a_press_on_its_column_and_its_heading_folds_it") else { return };
    let s = estate("table");
    std::fs::write(s.root.join("_global/settings.json"), json!({"zz.ten": 10, "zz.nine": 9, "zz.hundred": 100}).to_string()).unwrap();
    let url = s.url("/settings?q=zz.");
    const KEYS: &str = "[...document.querySelectorAll('table.keys td:nth-child(3) code')].map(e => e.textContent).join()";
    p.size(1440, 900);
    p.open(&url);
    assert!(p.within(STEP, "document.querySelector('th .ts')"), "every column with a name can be pressed: {}", p.js("document.querySelector('main').innerHTML"));
    assert_eq!(p.js(KEYS), json!("zz.hundred,zz.nine,zz.ten"));
    // Numbers go biggest first and by their size, not letter by letter; a second press turns them round.
    assert!(p.mouse("th:nth-child(2) .ts", true));
    assert_eq!((p.js(KEYS), p.js("document.querySelector('th:nth-child(2)').getAttribute('aria-sort')")), (json!("zz.hundred,zz.ten,zz.nine"), json!("descending")));
    assert!(p.mouse("th:nth-child(2) .ts", true));
    assert_eq!(p.js(KEYS), json!("zz.nine,zz.ten,zz.hundred"));
    // A fold is kept for the next visit.
    assert!(p.mouse("h2 .tf", true));
    assert!(!p.is("document.querySelector('table.keys').getClientRects().length"), "the heading folds its table");
    p.open(&url);
    assert!(p.within(STEP, "document.querySelector('h2 .tf[aria-expanded=false]')") && !p.is("document.querySelector('table.keys').getClientRects().length"), "a fold is kept");
    assert!(p.mouse("h2 .tf", true) && p.is("document.querySelector('table.keys').getClientRects().length"));
    // On a phone the settings table keeps the column names its page gives it, and the pick above it sorts the same.
    p.size(390, 844);
    p.open(&url);
    const PICK: &str = "document.querySelector('.tpick:has(+ .scroll table.keys) select')";
    assert!(p.within(STEP, PICK), "a phone sorts from the pick");
    assert!(!p.is("document.querySelector('tr.brief')"), "the page's own column names stand");
    p.js(&format!("(() => {{ const s = {PICK}; s.value = '1'; s.dispatchEvent(new Event('change')); }})()"));
    assert_eq!(p.js(KEYS), json!("zz.hundred,zz.ten,zz.nine"), "the pick sorts as a column's name does");

    // A table whose page names no columns gets them here: on a phone a row is a card of its first two cells, and a
    // press shows the rest under the names of their columns. Every page's own table arrives already named, so the
    // case is a table added without them.
    p.js("document.querySelector('main').insertAdjacentHTML('beforeend','<h2>Loose</h2><div class=\"scroll\"><table class=\"cols\" id=\"nameless\"><tr><th>One</th><th>Two</th><th>Three</th><th>Four</th></tr><tr><td>a1</td><td>b1</td><td>c1</td><td>d1</td></tr><tr><td>a2</td><td>b2</td><td>c2</td><td>d2</td></tr></table></div>');document.dispatchEvent(new Event('swapped'))");
    const CARD: &str = "document.querySelector('#nameless tr.brief .tm')";
    assert!(p.within(STEP, CARD), "a card is brief");
    assert!(!p.is("document.querySelector('#nameless tr.brief td:nth-child(3)').getClientRects().length"), "a brief card shows its first two cells");
    assert!(p.mouse("#nameless tr.brief .tm", true) && p.is("document.querySelector('#nameless td[data-l=Three]').getClientRects().length"), "a press opens it");
}

/// A screenshot pasted into the box is a file whose address the message carries; what is no image is pasted as ever.
#[test]
fn a_pasted_image_goes_into_the_message_as_a_file() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_pasted_image_goes_into_the_message_as_a_file") else { return };
    let s = estate("image");
    p.size(1440, 900);
    s.sign_in(&mut p);
    p.open(&s.url("/chat/alpha"));
    assert!(p.mouse("form.post textarea", true) && p.within(STEP, "document.onselectionchange.name === 'mark'"), "stepping into the box readies it for a picture");
    p.js("(() => { const d = new DataTransfer(); d.items.add(new File([Uint8Array.from(atob('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=='), c => c.charCodeAt(0))], 'shot.png', {type: 'image/png'})); \
        const t = document.querySelector('form.post textarea'); t.focus(); t.value = 'look at '; t.setSelectionRange(8, 8); \
        t.dispatchEvent(new ClipboardEvent('paste', {clipboardData: d, bubbles: true, cancelable: true})); return 1; })()");
    // Drawn from what was kept: the browser opens it, and no address of the server is read anywhere.
    const SHOWN: &str = "(b => b?.querySelector('img')?.naturalWidth === 1 && b.offsetHeight > 40)";
    assert!(p.within(STEP, &format!("{SHOWN}(document.querySelector('.pics .pic'))")), "a small picture above the box: {}", p.js("document.querySelector('.room').innerHTML.slice(-900)"));
    assert_eq!(p.js("document.querySelector('form.post textarea').value"), json!("look at "), "his words stay his words");
    p.press("Enter", 13);
    assert!(p.within(STEP, &format!("{SHOWN}([...document.querySelectorAll('#rows article:not(.pending)')].find(a => a.textContent.includes('look at'))?.querySelector('.pic'))")), "the message shows it");
    assert!(p.is("!document.querySelector('.pics') && !document.body.innerText.includes('chat-images')"), "none waits any more, and no address is read");
    let sent = s.rows("alpha").pop().unwrap()["text"].as_str().unwrap().to_owned();
    let path = sent.strip_prefix("look at [image ").and_then(|t| t.strip_suffix(']')).unwrap_or_else(|| panic!("the agent gets the address: {sent}"));
    assert!(std::fs::read(path).unwrap().starts_with(b"\x89PNG"));
}

/// Three things a reader of a long room does: the older rows come above what he reads, Latest can be pressed however high
/// the box has grown, and a new room is started beside the open one.
#[test]
fn a_long_room_is_read_back_and_left_again() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_long_room_is_read_back_and_left_again") else { return };
    let s = estate("read-back");
    s.sign_in(&mut p);
    const FIRST: &str = "document.querySelector('#rows > article[data-id]')";
    for (w, h) in [(1440, 900), (390, 844)] {
        p.size(w, h);
        p.open(&s.url("/chat/alpha?last=16"));
        assert!(p.within(STEP, "document.querySelector('#rows .more')"));
        p.js(&format!("document.querySelector('#rows').scrollTop = 0; window.was = {FIRST}.dataset.id; window.stood = {FIRST}.getBoundingClientRect().top; document.querySelector('#rows .more').click(); 0"));
        assert!(p.within(STEP, &format!("document.readyState === 'complete' && window.was !== {FIRST}?.dataset.id && document.querySelectorAll('#rows article[data-id]').length > 16")), "older rows came");
        const KEPT: &str = "document.querySelector(`#rows [data-id=\"${window.was}\"]`)?.getBoundingClientRect().top";
        assert!(p.within(STEP, &format!("Math.abs({KEPT} - stood) < 60")), "{w}: what he read stays: {}", p.js(&format!("[window.stood, {KEPT}]")));
        p.js("(() => { const t = document.querySelector('form.post textarea'); t.value = 'a\\n'.repeat(9); document.querySelector('#rows').scrollTop = 0; })()");
        assert!(p.within(STEP, "(b => { const r = b.getBoundingClientRect(); return r.height && document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === b; })(document.querySelector('.jump'))"), "{w}: Latest can be pressed");
        assert!(w < 760 || p.is("document.querySelector('.items .start').offsetHeight"), "a room can be started beside an open one");
        p.js("document.querySelector('#rows [data-id=a00000000027] .meta>button').click(); 0");
        assert!(p.within(STEP, "document.querySelector('#rows [data-reply=a00000000027]').matches('.flash')"), "{w}: the count of replies leads to the reply");
        p.js("document.querySelector('form.post textarea').value = ''; localStorage.clear(); 0");
    }
    p.size(1440, 900);
    assert!(p.mouse(".items .start", true) && p.within(STEP, "document.querySelector('#start form input[name=room]')?.offsetHeight"), "one press opens the form: {}", p.js("location.href"));
}

/// Every card at the foot of the lane names the speaker of its words: the question he typed reads as his, only the last
/// answer says newest, and the note under the cards claims only what stands under the agent's name.
#[test]
fn the_lane_labels_every_card_by_who_said_it() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("the_lane_labels_every_card_by_who_said_it") else { return };
    let s = estate("labels");
    let at = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let said = |text: &str| json!({"type": "assistant", "timestamp": at, "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
    let asked = |text: &str| json!({"type": "user", "timestamp": at, "origin": {"kind": "human"}, "message": {"role": "user", "content": text}});
    // The session holds a person's question, an older answer and the newest one: the page draws them oldest first.
    // The agent's record points at the session that holds the whole exchange.
    let home = s.root.join("homes/seat-one");
    std::fs::create_dir_all(home.join("projects/-srv-x")).unwrap();
    std::fs::create_dir_all(s.root.join("seats")).unwrap();
    std::fs::write(home.join("projects/-srv-x/sess-seat-one.jsonl"), format!("{}\n{}\n{}\n", asked("and the exchange?"), said("the older answer"), said("the newest answer"))).unwrap();
    std::fs::write(s.root.join("seats/seat-one.json"), json!({"seat": "seat-one", "state": "Working", "project": "alpha", "session": "sess-seat-one", "config_home": home}).to_string()).unwrap();
    s.sign_in(&mut p);
    p.size(1280, 900);
    p.open(&s.url(&format!("/chat/{}", fleetd_chat::store::dm_room("seat-one"))));
    assert!(p.within(STEP, "[...document.querySelectorAll('section.exchanges article')].length === 3"), "the three turns stand");
    let seen = p.js("[...document.querySelectorAll('section.exchanges article')].map(a => [a.className, a.querySelector('.meta').textContent.replace(/\\\\s+/g, ' ').trim()].join(' ~ ')).join(' ;; ')");
    let text = seen.as_str().unwrap().to_owned();
    // His question reads as his: not the seat's name, and the blue edge his room row has.
    let cards: Vec<&str> = text.split(" ;; ").collect();
    assert!(!cards[0].contains("said"), "the first card is his: {text}");
    assert!(cards[0].starts_with("turn mine asked typed ~ You, typed in its terminal") && !cards[0].contains("seat-one"), "his question reads as his, not under the agent's name: {text}");
    assert!(p.is("getComputedStyle(document.querySelector('section.exchanges article')).borderLeftColor === getComputedStyle(document.querySelector('#rows article.mine')).borderLeftColor"), "the blue edge is the one his chat message has: {text}");
    // Only the last answer is the newest; the older one says so.
    assert!(cards[1].starts_with("turn ~ seat-one") && !cards[1].contains("newest") && p.is("!!document.querySelector('details.turns:not([open]) article')"), "the older one is a remark, folded: {text}");
    assert!(cards[2].contains("newest answer") && p.is("!!document.querySelectorAll('section.exchanges article:last-of-type .reply').length"), "the newest keeps Reply: {text}");
    assert!(text.matches("newest answer").count() == 1, "only the last answer is the newest: {text}");
}

/// danger: lost-data: what he half wrote, or has marked, is gone when the lane draws itself again.
/// An open lane follows its agent's own session: what the agent writes comes onto the page by itself. What he has open, half
/// written, marked or scrolled to stays as it is.
#[test]
fn an_open_lane_follows_its_agent_and_keeps_what_he_has_in_hand() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("an_open_lane_follows_its_agent_and_keeps_what_he_has_in_hand") else { return };
    let s = estate("follow");
    agent(&s, "seat-one", "The first of all.");
    let session = s.root.join("homes/seat-one/projects/-srv-x/sess-seat-one.jsonl");
    // Each turn has a time of its own, as in a session.
    let (began, turn) = (fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0, std::cell::Cell::new(0));
    let now = || { turn.set(turn.get() + 1); fleetd_infra::time::UtcTimestamp::from_unix_parts(began + turn.get(), 0).unwrap().format_utc_seconds() };
    let write = |rec: Value| writeln!(std::fs::OpenOptions::new().append(true).open(&session).unwrap(), "{rec}").unwrap();
    let said = |text: &str, stop: &str| write(json!({"type": "assistant", "timestamp": now(), "message": {"role": "assistant", "stop_reason": stop, "content": [{"type": "text", "text": text}]}}));
    let asked = |text: &str| write(json!({"type": "user", "timestamp": now(), "origin": {"kind": "human"}, "message": {"role": "user", "content": text}}));
    let picture = |p: &mut Page, name: &str| if let Some(dir) = std::env::var_os("CONV_PICTURES") { p.picture(&PathBuf::from(dir).join(name)); };
    asked("Move the backup to the second disk, and say when it is safe to take the old one out.");
    said("I look at what is on both disks first.", "tool_use");
    said("The second disk has room; the copy runs.", "tool_use");
    said(&"The backup is on the second disk and read back whole. You can take the old one out.\n\nWhat I checked: every file of the old disk is on the new one, and the last night's run wrote there.\n\n".repeat(6), "end_turn");
    asked("Good. Now the same for the pictures.");
    said("I count the pictures.", "tool_use");
    write(json!({"type": "attachment", "timestamp": now(), "attachment": {"type": "queued_command", "prompt": "a program's line", "commandMode": "prompt", "origin": {"kind": "peer"}, "isMeta": true}}));
    said("The copy of the pictures runs; about ten minutes.", "tool_use");
    s.sign_in(&mut p);
    let lane = s.url(&format!("/chat/{}", fleetd_chat::store::dm_room("seat-one")));
    p.size(960, 900);
    p.open(&lane);
    picture(&mut p, "conv-after-960.png");
    p.size(390, 844);
    p.open(&lane);
    assert!(p.within(STEP, "document.querySelector('.now')?.textContent.includes('about ten minutes')"), "{}", p.js("document.querySelector('#rows').innerHTML"));
    const FOOT: &str = "(() => { const r = document.querySelector('#rows'); return r.scrollHeight - r.scrollTop - r.clientHeight < 40; })()";
    assert!(p.is(FOOT) && p.is("document.documentElement.scrollWidth === 390"), "the newest stands beside the box");
    // While it has no answer to his newest words, the answer before them stands too, whole.
    assert!(p.is("document.querySelectorAll('.exchanges > .last').length === 1 && !document.querySelector('.exchanges > .long:not(.mine)')"));
    picture(&mut p, "conv-after-390-working.png");
    // Half-typed words, an open fold and his place in the box, over an answer that comes by itself.
    assert!(p.mouse("form.post textarea", true));
    p.type_text("half a thought");
    p.js("document.querySelector('form.post textarea').setSelectionRange(4, 4); [...document.querySelectorAll('.exchanges > details.turns')].pop().open = true; 0");
    let wrote = std::time::Instant::now();
    said("The pictures are on the second disk too.", "end_turn");
    assert!(p.within(STEP, "document.querySelector('.exchanges > .last:last-of-type')?.textContent.includes('too.')"), "{}", p.js("document.querySelector('#rows').innerHTML"));
    eprintln!("MEASURE a line in the session stands on the open page after {:?}", wrote.elapsed());
    assert!(p.is("(t => t.value === 'half a thought' && t.selectionStart === 4 && document.activeElement === t)(document.querySelector('form.post textarea'))"), "his draft and the cursor stay");
    assert!(p.is("[...document.querySelectorAll('.exchanges > details.turns')].pop().open") && p.is(FOOT), "his fold stays open");
    picture(&mut p, "conv-after-390.png");
    // Words he marks are not taken from under him: the page is drawn again when he lets go.
    const DRAWS: &str = "performance.getEntriesByType('resource').filter(e => e.initiatorType === 'fetch').length";
    p.js("(() => { const t = document.querySelector('.exchanges > .last:last-of-type .txt').firstChild; getSelection().setBaseAndExtent(t, 4, t, 12); })()");
    let drawn = p.js(DRAWS);
    said(&"One more word on that, and it is a long one.\n\n".repeat(30), "end_turn");
    assert!(p.within(STEP, &format!("{DRAWS} > {drawn}")));
    assert_eq!(p.js("getSelection().toString()"), json!("pictures"), "his mark stays");
    p.js("getSelection().removeAllRanges(); 0");
    assert!(p.within(STEP, "document.querySelector('#rows').textContent.includes('One more word')"), "it comes when he lets go");
    // Scrolled up, nothing moves; the press at the foot says there is a new answer.
    p.js("document.querySelector('#rows').scrollTop = 200; 0");
    assert!(p.within(STEP, "document.querySelector('.jump:not([hidden])')"));
    const PLACE: &str = "(a => [Math.round(a.getBoundingClientRect().top / 20), a.matches('.long:not(.open)'), a.querySelector('.txt').textContent.length].join())([...document.querySelectorAll('.exchanges .turn')].find(a => a.textContent.includes('a long one')))";
    let place = p.js(PLACE);
    said("And the last of it.", "end_turn");
    assert!(p.within(STEP, "document.querySelector('.jump:not([hidden])')?.textContent === 'New answer'"), "{}", p.js("document.querySelector('.jump').outerHTML"));
    assert_eq!(p.js(PLACE), place, "his place stays");
    picture(&mut p, "conv-after-390-scrolled.png");
    assert!(p.mouse(".jump", true) && p.within(STEP, FOOT) && p.within(STEP, "document.querySelector('.jump').hidden"));
    // Newer words of a turn he reads, shorter and different, are no shortened form of the old ones: they are shown.
    const LONG: &str = "[...document.querySelectorAll('.exchanges .turn')].find(a => a.textContent.includes('a long one'))";
    let t = p.js(&format!("({LONG}).dataset.t"));
    p.js(&format!("({LONG}).scrollIntoView(); 0"));
    let was = std::fs::read_to_string(&session).unwrap();
    let long = serde_json::to_string(&"One more word on that, and it is a long one.\n\n".repeat(30)).unwrap();
    assert!(was.contains(&long));
    std::fs::write(&session, was.replace(&long, "\"Put otherwise.\"")).unwrap();
    said("Said after that.", "end_turn");
    assert!(p.within(STEP, "document.querySelector('#rows').textContent.includes('Said after that.')"));
    assert_eq!(p.js(&format!("document.querySelector('[data-t=\"' + {t} + '\"] .txt').textContent")), json!("Put otherwise."), "he reads the old words");
}

#[test]
fn a_call_in_an_agents_lane_speaks_each_answer_and_listens_again() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_call_in_an_agents_lane_speaks_each_answer_and_listens_again") else { return };
    let root = new_root("lane-call");
    let s = estate_over(root.clone());
    let mut settings: Value = serde_json::from_str(&sams_settings(3_600)).unwrap();
    // Typed words stand for his voice; the speech goes the way of the speech server, which this page plays itself.
    settings["console.voice_mock"] = json!(true);
    settings["console.voice_tts"] = json!("kokoro");
    std::fs::write(root.join("_global/settings.json"), settings.to_string()).unwrap();
    agent(&s, "seat-one", "What it said in its own session, before the call.");
    let lane = fleetd_chat::store::dm_room("seat-one");
    let file = format!("dm/{}", lane.trim_start_matches("dm-"));
    let writes = |id: usize, text: &str| {
        let mut r = row(id, "seat-one", text);
        r["ts"] = json!(fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds());
        s.append(&file, &r);
    };
    s.sign_in(&mut p);
    p.size(390, 844);
    p.open(&s.url(&format!("/chat/{lane}")));
    assert!(p.within(STEP, "document.querySelector('.vmic') && document.querySelector('.exchanges')"), "{}", p.js("document.querySelector('.room').outerHTML.slice(0, 900)"));
    p.js("(() => { const real = window.fetch; window.asked = []; const wav = new Uint8Array(44 + 3200), v = new DataView(wav.buffer), t = (o, s) => [...s].forEach((c, i) => v.setUint8(o + i, c.charCodeAt(0))); \
        t(0, 'RIFF'); v.setUint32(4, 36 + 3200, true); t(8, 'WAVEfmt '); v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, 1, true); v.setUint32(24, 16000, true); v.setUint32(28, 32000, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true); t(36, 'data'); v.setUint32(40, 3200, true); \
        window.fetch = (u, i) => { if (u !== '/api/owner/voice/tts') return real(u, i); window.asked.push(JSON.parse(i.body).text); return Promise.resolve(new Response(wav.slice(), {status: 200})); }; })()");
    assert!(p.mouse(".vmic", true));
    const LISTENS: &str = "document.querySelector('.voverlay').dataset.vstate === 'listening'";
    assert!(p.within(STEP, LISTENS), "{}", p.js("document.querySelector('.voverlay')?.dataset.vstate"));
    let said = |p: &mut Page| p.js("window.asked.join(' | ')").as_str().unwrap().to_owned();
    let say = |p: &mut Page, words: &str| {
        p.js(&format!("(() => {{ const i = document.querySelector('.vdemoin input'); i.value = {}; i.nextSibling.click(); }})()", json!(words)));
        assert!(p.within(STEP, "document.querySelector('.voverlay').dataset.vstate === 'thinking'"), "{words}: his words went out");
    };
    // The agent takes its time: once he is told that his words arrived. A row of a program's kind is no answer.
    say(&mut p, "How is the build?");
    let told = p.within(Duration::from_secs(20), "window.asked.some(t => t.includes('I will read you the answer'))");
    writes(101, "[task-released] task/1");
    assert!(p.within(STEP, "document.querySelector('#rows').textContent.includes('task-released')"));
    writes(102, "The build is green. It took nine minutes.");
    assert!(p.within(STEP, "document.querySelector('.exchanges > [data-id=a00000000066]')"), "{}", p.js("document.querySelector('#rows').innerHTML"));
    assert!(p.within(STEP, "window.asked.includes('It took nine minutes.')"), "the answer stands on the page and was never spoken: {}", said(&mut p));
    assert!(told, "nothing told him that his words arrived: {}", said(&mut p));
    assert!(p.within(STEP, LISTENS), "it listens again");
    // One answer, and a second row of the same agent later.
    say(&mut p, "And the tests?");
    writes(103, "The tests run now.");
    assert!(p.within(STEP, "window.asked.includes('The tests run now.')") && p.within(STEP, LISTENS), "{}", said(&mut p));
    writes(104, "They are all green.");
    assert!(p.within(STEP, "window.asked.includes('They are all green.')") && p.within(STEP, LISTENS), "{}", said(&mut p));
    // The screen goes dark while he waits: the answer is spoken all the same.
    say(&mut p, "Then land it.");
    p.js("Object.defineProperty(document, 'hidden', {configurable: true, get: () => window.dark}); window.dark = true; document.dispatchEvent(new Event('visibilitychange'))");
    writes(105, "It is on main.");
    assert!(p.within(STEP, "window.asked.includes('It is on main.')"), "with the screen dark: {}", said(&mut p));
    p.js("window.dark = false; document.dispatchEvent(new Event('visibilitychange'))");
    assert!(p.within(STEP, LISTENS), "it listens when the screen is on again");
    let all = said(&mut p);
    assert_eq!(all.matches("I will read you the answer").count(), 1, "said once, and only where he waited: {all}");
    assert!(!all.contains("task-released") && !all.contains("own session"), "{all}");
    let at = |t: &str| all.find(t).unwrap();
    assert!(at("I will read you") < at("The build is green.") && at("It took nine") < at("The tests run") && at("all green") < at("on main"), "in order: {all}");
    assert_eq!(s.rows(&file).iter().filter(|r| r["text"].as_str().is_some_and(|t| t.contains("How is the build?") || t.contains("And the tests?") || t.contains("Then land it."))).count(), 3, "his words went out once each");
    // He is on the line, for every part that asks; and off it when he hangs up.
    let on_line = || fleetd_infra::oncall::call_is_open(&root, crate::voice_call::now_epoch_ms() / 1000, 600, 0);
    assert!(on_line(), "the call left no record");
    assert!(p.mouse(".vclose", true));
    crate::testwait::until("the record says that he hung up", || !on_line());
}

/// A sentence of the agent's, in a line it wrote while working or in its answer, is answered by a tap: it reaches the lane
/// as a quote above the new words.
#[test]
fn a_tapped_sentence_of_the_agents_arrives_in_its_lane_as_a_quote() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_tapped_sentence_of_the_agents_arrives_in_its_lane_as_a_quote") else { return };
    let s = estate("tapped");
    agent(&s, "seat-one", "First of all.");
    let at = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let said = |text: &str, stop: &str| json!({"type": "assistant", "timestamp": at, "message": {"role": "assistant", "stop_reason": stop, "content": [{"type": "text", "text": text}]}});
    let asked = json!({"type": "user", "timestamp": at, "origin": {"kind": "human"}, "message": {"role": "user", "content": "Copy the photos to the second disk."}});
    let working = said("The second disk has room. The copy runs now.", "tool_use");
    std::fs::write(s.root.join("homes/seat-one/projects/-srv-x/sess-seat-one.jsonl"), format!("{asked}\n{working}\n")).unwrap();
    s.sign_in(&mut p);
    let lane = s.url(&format!("/chat/{}", fleetd_chat::store::dm_room("seat-one")));
    // The middle of the words `from` once the page stands still, and a tap there.
    let spot = |p: &mut Page, from: &str| {
        p.js(&format!("(async () => {{ const at = () => {{ const t = [...document.querySelectorAll('.exchanges .turn:not(.asked) .txt, .pane .words')].find(e => e.textContent.includes({from})).firstChild, r = document.createRange(), i = t.data.indexOf({from}); r.setStart(t, i); r.setEnd(t, i + {from}.length); const b = r.getClientRects()[0]; return [b.x + b.width / 2, b.y + b.height / 2]; }}, drawn = () => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(() => setTimeout(done)))); let was, now = at(); do {{ was = now; await drawn(); now = at(); }} while ('' + was !== '' + now); return now; }})()", from = json!(from)))
    };
    let press = |p: &mut Page, at: &Value| {
        for kind in ["mousePressed", "mouseReleased"] {
            p.call("Input.dispatchMouseEvent", json!({"type": kind, "x": at[0], "y": at[1], "button": "left", "clickCount": 1}));
        }
    };
    let tap = |p: &mut Page, from: &str| { let at = spot(p, from); press(p, &at); };
    // Once the page has drawn the grown box, the sentence is where his finger still is: his second tap finds it.
    let again = |p: &mut Page, from: &str, at: &Value| {
        assert_eq!(&spot(p, from), at, "the sentence he tapped moved away under his finger");
        press(p, at);
    };
    const BAR: &str = "document.querySelector('.quoted span')?.textContent";
    const PLACE: &str = "JSON.stringify([document.querySelector('#rows').scrollTop, document.querySelector('#rows .turn').getBoundingClientRect().top])";
    for (w, h) in [(1440, 900), (390, 844)] {
        let picture = |p: &mut Page, name: &str| if let Some(dir) = std::env::var_os("CONV_PICTURES") { p.picture(&PathBuf::from(dir).join(format!("{name}-{w}.png"))); };
        p.size(w, h);
        p.open(&lane);
        assert!(p.within(STEP, "performance.getEntriesByType('resource').some(e => e.name.endsWith('/console_box.js'))"));
        picture(&mut p, "1-before-tap");
        let place = p.js(PLACE);
        tap(&mut p, "copy runs");
        assert_eq!(p.js(BAR), json!("The copy runs now."), "{w} px");
        assert_eq!(p.js(PLACE), place, "{w} px: nothing moved");
        assert!(p.is("document.activeElement.matches('form.post textarea') && document.querySelector('form.post textarea').value === ''"), "{w} px: the cursor is in the empty box");
        picture(&mut p, "2-after-tap");
        tap(&mut p, "copy runs");
        assert!(p.is("!document.querySelector('.quoted')"), "{w} px: a second tap takes it away");
    }
    tap(&mut p, "has room");
    p.type_text("How much is left?");
    p.press("Enter", 13);
    let room = format!("dm/{}", fleetd_chat::store::dm_room("seat-one").trim_start_matches("dm-"));
    let rows = || s.rows(&room).iter().map(|r| r["text"].as_str().unwrap_or("").to_owned()).collect::<Vec<_>>();
    assert!(p.within(STEP, "!document.querySelector('#rows article.pending')"));
    assert_eq!(rows().last().map(String::as_str), Some("> The second disk has room.\nHow much is left?"), "{:?}", rows());
    assert!(p.is("!document.querySelector('.quoted') && document.querySelector('#rows').textContent.includes('> The second disk has room.')"));
    // He answers point by point, as he does in a pane: a tap while the box holds words goes below them, each quote
    // over its own answer. Of 164 prompts of a week that quoted a line, 30 quoted two or more.
    const BOX: &str = "document.querySelector('form.post textarea').value";
    for (w, h) in [(1440, 900), (390, 844)] {
        p.size(w, h);
        tap(&mut p, "has room");
        p.type_text("How much?");
        let at = spot(&mut p, "copy runs");
        press(&mut p, &at);
        assert_eq!((p.js(BOX), p.is("!document.querySelector('.quoted')")), (json!("> The second disk has room.\nHow much?\n\n> The copy runs now.\n"), true), "{w} px");
        again(&mut p, "copy runs", &at);
        assert_eq!(p.js(BOX), json!("> The second disk has room.\nHow much?"), "{w} px: a second tap takes it away");
        tap(&mut p, "copy runs");
        assert!(p.is("document.activeElement.matches('form.post textarea')"), "{w} px: he goes on typing");
        p.type_text("Stop it.");
        if let Some(dir) = std::env::var_os("CONV_PICTURES") { p.picture(&PathBuf::from(dir).join(format!("3-two-answers-{w}.png"))); }
        p.press("Enter", 13);
        assert!(p.within(STEP, "document.querySelector('form.post textarea').value === '' && !document.querySelector('#rows article.pending')"));
        assert_eq!(rows().last().map(String::as_str), Some("> The second disk has room.\nHow much?\n\n> The copy runs now.\nStop it."), "{w} px: {:?}", rows());
    }
    p.size(1440, 900);
    // Words he marks by hand are what a tap on them quotes.
    p.js("(() => { const t = document.querySelector('.exchanges .turn:not(.asked) .txt').firstChild, i = t.data.indexOf('second disk'); getSelection().setBaseAndExtent(t, i, t, i + 11); })()");
    tap(&mut p, "second disk");
    assert_eq!(p.js(BAR), json!("second disk"));
    // The agent's own page takes the same tap, the first one too; there its box shows every quote, also the first.
    const OWN: &str = "document.querySelector('#write textarea').value";
    for (w, h) in [(1440, 900), (390, 844)] {
        p.size(w, h);
        p.open(&s.url("/seats?seat=seat-one"));
        assert!(p.within(STEP, "performance.getEntriesByType('resource').some(e => e.name.endsWith('/console_box.js'))"), "{w} px: ready before his first tap");
        tap(&mut p, "copy runs");
        assert_eq!(p.js(OWN), json!("> The copy runs now.\n"), "{w} px");
        assert!(p.is("document.activeElement.matches('#write textarea')"), "{w} px: the cursor is in the box");
        p.type_text("Stop it.");
        let at = spot(&mut p, "has room");
        press(&mut p, &at);
        assert_eq!(p.js(OWN), json!("> The copy runs now.\nStop it.\n\n> The second disk has room.\n"), "{w} px");
        again(&mut p, "has room", &at);
        assert_eq!(p.js(OWN), json!("> The copy runs now.\nStop it."), "{w} px: a second tap takes it away");
        if let Some(dir) = std::env::var_os("CONV_PICTURES") { p.picture(&PathBuf::from(dir).join(format!("4-own-page-{w}.png"))); }
        assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "{w} px: nothing sideways");
    }
    // What the agent writes while his finger is down is drawn when he lets go: a line made anew under it gives no click.
    p.size(390, 844);
    p.open(&lane);
    assert!(p.within(STEP, "performance.getEntriesByType('resource').some(e => e.name.endsWith('/console_box.js'))"));
    const DRAWS: &str = "performance.getEntriesByName(location.href).length";
    let (at, drawn) = (spot(&mut p, "copy runs"), p.js(DRAWS));
    p.call("Input.dispatchMouseEvent", json!({"type": "mousePressed", "x": at[0], "y": at[1], "button": "left", "clickCount": 1}));
    writeln!(std::fs::OpenOptions::new().append(true).open(s.root.join("homes/seat-one/projects/-srv-x/sess-seat-one.jsonl")).unwrap(), "{}", said("And one more line.", "tool_use")).unwrap();
    assert!(p.within(STEP, &format!("{DRAWS} > {drawn}")));
    p.js("new Promise(done => setTimeout(done, 200))");
    let held = p.js(DRAWS);
    p.call("Input.dispatchMouseEvent", json!({"type": "mouseReleased", "x": at[0], "y": at[1], "button": "left", "clickCount": 1}));
    assert_eq!(p.js(BAR), json!("The copy runs now."), "a row came while his finger was down");
    assert!(p.within(STEP, &format!("{DRAWS} > {held}")), "and it is drawn when he lets go");
    // A right press opens the browser's menu, which keeps the release: nothing is held for it.
    let at = spot(&mut p, "copy runs");
    p.call("Input.dispatchMouseEvent", json!({"type": "mousePressed", "x": at[0], "y": at[1], "button": "right", "clickCount": 1}));
    writeln!(std::fs::OpenOptions::new().append(true).open(s.root.join("homes/seat-one/projects/-srv-x/sess-seat-one.jsonl")).unwrap(), "{}", said("A line after the menu.", "tool_use")).unwrap();
    assert!(p.within(STEP, "document.querySelector('#rows').textContent.includes('A line after the menu.')"), "a right press holds the lane for ever");
}

/// 442 of his 1,759 prompts of two weeks quoted a line of the agent's own words, and the chat's Reply took only the first
/// line of an answer. Any words he marks go into the box as a quote; in a room they also reply to the message they are from.
#[test]
fn the_words_he_marks_go_into_the_box_as_a_quote() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("the_words_he_marks_go_into_the_box_as_a_quote") else { return };
    let s = estate("quote");
    let at = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let answer = json!({"type": "assistant", "timestamp": at, "message": {"role": "assistant", "content": [{"type": "text", "text": "First line of it.\n\nThe gate ran twice.\nIt is green on both boxes."}]}});
    let asked = json!({"type": "user", "timestamp": at, "origin": {"kind": "human"}, "message": {"role": "user", "content": "did the gate run?"}});
    // Its own session holds a whole exchange, the question first and the answer last, newest last on the page: the
    // answer he quotes stands under what was written to it, not alone on the lane.
    agent(&s, "seat-one", "First line of it.\n\nThe gate ran twice.\nIt is green on both boxes.");
    std::fs::write(s.root.join("homes/seat-one/projects/-srv-x/sess-seat-one.jsonl"), format!("{asked}\n{answer}\n")).unwrap();
    s.sign_in(&mut p);
    // Mark from the end of one string to the end of another inside the first element "what" that holds both.
    let mark = |p: &mut Page, what: &str, from: &str, to: &str| p.js(&format!(
        "(() => {{ const e = [...document.querySelectorAll({})].find(e => e.textContent.includes({to})), t = e.firstChild; \
         getSelection().setBaseAndExtent(t, t.data.indexOf({from}), t, t.data.indexOf({to}) + {to}.length); return 1; }})()", json!(what), from = json!(from), to = json!(to)));
    const BOX: &str = "document.querySelector('form[data-write] textarea').value";
    const SHOWN: &str = "(() => { const b = document.querySelector('#quote'); if (!b || b.hidden) return false; const r = b.getBoundingClientRect(); return r.width > 0 && r.left >= 0 && r.right <= innerWidth && r.top >= 0 && r.bottom <= innerHeight; })()";
    let lane = format!("/chat/{}", fleetd_chat::store::dm_room("seat-one"));
    for (w, h) in [(1440, 900), (390, 844)] {
        p.size(w, h);
        // The agent's own page and its lane on Chat take a quote the same way. On the lane the answer is the newest
        // turn of the exchange (chat::exchange_cards), a card that is not the one answer alone.
        for (path, words) in [("/seats?seat=seat-one", ".words"), (lane.as_str(), ".exchanges .turn .txt")] {
            p.open(&s.url(path));
            assert!(!p.is("document.querySelector('#quote')"), "{w} px {path}: nothing offers a quote before he marks words");
            mark(&mut p, words, "The gate", "both boxes.");
            assert!(p.within(STEP, SHOWN), "{w} px {path}: Quote stands under the marked words");
            assert!(p.mouse("#quote", true));
            assert_eq!(p.js(BOX), json!("> The gate ran twice.\n> It is green on both boxes.\n"), "{w} px {path}");
            assert!(p.is("document.querySelector('#quote').hidden && document.activeElement.matches('form[data-write] textarea')"), "{w} px {path}: the cursor is in the box");
            p.type_text("which boxes?");
            mark(&mut p, words, "First", "of it.");
            assert!(p.within(STEP, SHOWN) && p.mouse("#quote", true));
            assert_eq!(p.js(BOX), json!("> The gate ran twice.\n> It is green on both boxes.\nwhich boxes?\n> First line of it.\n"), "{w} px {path}: a second quote goes below what he wrote");
            // A page longer than the screen gives its scroll bar some of the width.
            assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "{w} px {path}: nothing sideways");
            // What he leaves in a lane's box would wait there for the next width.
            p.js("document.querySelector('form[data-write] textarea').value = ''; 0");
        }
    }
    p.size(1440, 900);
    p.open(&s.url("/chat/alpha"));
    mark(&mut p, "article[data-id=a00000000027] .txt", "which day", "move?");
    assert!(p.within(STEP, SHOWN) && p.mouse("#quote", true));
    assert!(p.is("document.querySelector('.replying').textContent.includes('seat-one')"), "a quote in a room replies to its message");
    p.type_text("Thursday");
    p.press("Enter", 13);
    assert!(p.within(STEP, "[...document.querySelectorAll('#rows article:not(.pending)')].some(a => a.textContent.includes('Thursday') && a.textContent.includes('> which day'))"));
    let last = s.rows("alpha").pop().unwrap();
    assert_eq!((&last["text"], &last["reply_to"]), (&json!("@seat-one \n> which day for the move?\nThursday"), &json!("a00000000027")), "{last}");
    // Marks that end leave no button behind, and a reader without a box gets none.
    mark(&mut p, "article[data-id=a00000000027] .txt", "which day", "move?");
    assert!(p.within(STEP, SHOWN));
    // A message that comes in draws the room again, and his mark stands: he was reading, not they.
    s.append("alpha", &row(61, "seat-two", "somebody else meanwhile"));
    assert!(p.within(STEP, "[...document.querySelectorAll('#rows article')].some(a => a.textContent.includes('somebody else meanwhile'))"));
    assert_eq!(p.js("getSelection().toString()"), json!("which day for the move?"), "a message that came in took his mark");
    assert!(p.is(SHOWN));
    p.js("getSelection().removeAllRanges(); 0");
    assert!(p.within(STEP, "document.querySelector('#quote').hidden"));
}

/// 118 of the same prompts showed a picture. The box takes one from a file or the camera roll, on Chat and on the agent's
/// own page, and a photo over the console's limit is made to fit before it is sent.
#[test]
fn a_picture_is_added_with_a_press_on_a_phone() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_picture_is_added_with_a_press_on_a_phone") else { return };
    let s = estate("picture");
    agent(&s, "seat-one", "Show me the screen.");
    s.sign_in(&mut p);
    p.size(390, 844);
    let lane = format!("/chat/{}", fleetd_chat::store::dm_room("seat-one"));
    for path in ["/seats?seat=seat-one", lane.as_str()] {
        p.open(&s.url(path));
        // The browser's own picker is not drawn here: it hands over one photo of 5 to 6 MB, twice as wide as a screen.
        p.js("(async () => { const c = document.createElement('canvas'); c.width = 4000; c.height = 1500; const x = c.getContext('2d'), d = x.createImageData(4000, 350); \
            for (let i = 0; i < d.data.length; i++) d.data[i] = i % 4 === 3 ? 255 : Math.random() * 256; x.putImageData(d, 0, 0); \
            const photo = new File([await new Promise(ok => c.toBlob(ok, 'image/png'))], 'photo.png', {type: 'image/png'}); window.photoSize = photo.size; \
            HTMLInputElement.prototype.click = function () { window.picked = this.accept; const t = new DataTransfer(); t.items.add(photo); this.files = t.files; this.dispatchEvent(new Event('change')); }; })()");
        assert!(p.js("photoSize").as_u64().unwrap() > 4_000_000, "the photo is over what is sent as it is");
        assert!(p.mouse("form[data-write] [data-picture]", true), "{path}: Picture is beside Send");
        assert!(p.within(STEP, "document.querySelector('.pics .pic img')?.naturalWidth"), "{path}: {}", p.js("document.querySelector('#said').textContent"));
        assert_eq!(p.js("picked"), json!("image/png,image/jpeg,image/webp"));
        let kept = p.js("document.querySelector('.pics .pic').dataset.pic");
        assert!(std::fs::metadata(s.root.join("console/chat-images").join(kept.as_str().unwrap())).unwrap().len() < 4_000_000, "{path}: it was made to fit");
        assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "{path}: nothing sideways");
    }
    // What the console refuses is said in its words, and nothing goes into the box.
    p.js("HTMLInputElement.prototype.click = function () { const t = new DataTransfer(); t.items.add(new File(['no'], 'a.png', {type: 'image/png'})); this.files = t.files; this.dispatchEvent(new Event('change')); }; document.querySelector('.pics .button').click(); 0");
    assert!(p.mouse("form[data-write] [data-picture]", true));
    assert!(p.within(STEP, "document.querySelector('#said.bad')?.textContent.includes('PNG, JPEG or WebP')"), "{}", p.js("document.querySelector('#said').textContent"));
    assert!(p.is("!document.querySelector('.pics') && !document.querySelector('form[data-write] textarea').value"));
}

#[test]
fn work_and_capacity_are_short_on_a_phone_whatever_they_hold() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("work_and_capacity_are_short_on_a_phone_whatever_they_hold") else { return };
    let s = estate("short");
    s.sign_in(&mut p);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let states = ["in_progress", "open", "open", "abandoned"];
    let tasks: Vec<Value> = (0..230).map(|i| json!({"id": format!("task/{}", 14_000 + i), "title": format!("A console page of thing {i} says what it holds in one line, and what did not read, with its reason, before anything else is drawn below it"),
        "project": format!("project-with-a-name-{}", i % 27), "owner": format!("a-seat-with-a-name-{}", i % 9), "state": states[i % 4], "priority": format!("P{}", i % 4), "updated_at": now - 3600.0 * i as f64, "labels": ["owner-ask"]})).collect();
    let plan: Vec<Value> = tasks.iter().filter(|t| t["state"] == "open").map(|t| { let mut t = t.clone(); t["now"] = json!([{"seat": "a-seat-with-a-name-1", "why": "2 free lanes"}]); t["later"] = json!([{"seat": "a-seat-with-a-name-2", "until": "asleep (once woken)"}]); t }).collect();
    let work = json!({"document": {"state": "ok", "tasks": tasks, "gate": 26, "read_at": now}, "plan": {"state": "ok", "items": plan, "resources": {"state": "ok"}}});
    let seats: Vec<Value> = (0..146).map(|i| json!({"seat": format!("a-seat-with-a-name-number-{i}"), "project": format!("project-{}", i % 15), "family": "claude", "state": if i % 3 == 0 { "Asleep" } else { "Working" }, "running": i % 5, "cap": 8, "cap_source": "family default", "room": 8 - i % 5})).collect();
    let pools: Vec<Value> = (0..15).map(|i| json!({"name": format!("pool of family {i}"), "family": "f", "scope": "shared", "state": "ON PACE", "act": null, "left_pct": 60.0, "capacity_pct": 100.0, "actual_pct_per_h": 0.4, "says": "", "accounts": 1,
        "draw": [{"label": "one", "left_pct": 60.0, "pool_pct": 60.0, "size": 1.0, "reset_h": 90.0, "why": null}]})).collect();
    let capacity = json!({"records": seats, "supply": {"state": "ok", "pools": pools}});
    let data = |facts: &Value| crate::backing::PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().unwrap().clone() };
    let (work, capacity) = (data(&work), data(&capacity));
    let mut long = Vec::new();
    for (w, h) in [(390, 844), (1024, 900), (1440, 900)] {
        p.size(w, h);
        for (path, tabs) in [("/work", crate::work_page::TABS), ("/capacity", crate::capacity_page::TABS)] {
            p.open(&s.url(path));
            p.as_wide_as_arial();
            for (i, (tab, _)) in tabs.iter().enumerate() {
                let query = Map::from_iter([("tab".to_owned(), json!(tab))]);
                let html = if path == "/work" { crate::work_page::draw(&work, None, &query, &ConsoleSettings::default(), true) } else { crate::capacity_page::draw(&capacity, None, &query, &ConsoleSettings::default(), true) };
                let size = p.js(&format!("(() => {{ document.querySelector('main').innerHTML = {}; return [document.documentElement.scrollHeight, document.documentElement.scrollWidth]; }})()", json!(html)));
                let (tall, wide) = (size[0].as_i64().unwrap(), size[1].as_i64().unwrap());
                eprintln!("LENGTH {w} px {path}?tab={tab}: {tall} px");
                if wide > i64::from(w) { long.push(format!("{w} px {path}?tab={tab}: {wide} px wide")); }
                if tall > i64::from(h) * if i == 0 { 5 } else { 6 } / 2 { long.push(format!("{w} px {path}?tab={tab}: {tall} px high")); }
            }
        }
    }
    assert!(long.is_empty(), "too long or too wide:\n{}", long.join("\n"));
}

#[test]
fn the_first_agent_is_on_the_first_screen_of_a_phone_and_a_tablet() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("the_first_agent_is_on_the_first_screen_of_a_phone_and_a_tablet") else { return };
    let s = estate("small");
    s.sign_in(&mut p);
    let (names, projects) = (["planner", "water", "scale", "timer", "index-of-the-old-books", "loans", "maps"], ["garden", "kitchen", "library", "travel"]);
    let states = ["Working", "Listening", "Listening", "Working", "Asleep", "Paused", "Crashed", "Listening"];
    let now = fleetd_infra::time::now_epoch();
    for dir in ["seats", "_global/.state/seat-mood"] { std::fs::create_dir_all(s.root.join(dir)).unwrap(); }
    for i in 0..25 {
        let (project, state) = (projects[i % 4], states[i % 8]);
        let seat = format!("{project}-{}{}", names[i % 7], if i < 7 { String::new() } else { format!("-{i}") });
        let dot = |color: &str, detail: &str| json!({"color": color, "detail": detail});
        std::fs::write(s.root.join(format!("seats/{seat}.json")), json!({"seat": seat, "state": state, "project": project, "last_turn_age": 40 + i * i * 90, "running": i % 9, "cap": 8, "face": "(o_o)",
            "model": "claude-opus-4-6", "program": "claude", "traits": {
            "hooks": if i % 9 == 1 { dot("red", "settings.json is missing in its home, so no hook of it runs") } else { dot("green", "read") },
            "rules": if i % 9 == 1 { dot("yellow", "two of its rules did not arrive") } else { dot("green", "read") },
            "waiter": if i % 7 == 3 { dot("yellow", "no waiter runs") } else { dot("green", "runs") },
            "skills": if i % 9 == 1 || i % 7 == 3 { dot("yellow", "3 skills are not linked") } else { dot("green", "read") },
            "mcps": dot("green", "read"), "harness": dot("green", "newest"), "cred_home": dot("green", "read"), "project": dot("green", "read"), "name": dot("green", "read"), "face": dot("green", "read"), "carry": dot("green", "read")}}).to_string()).unwrap();
        if i % 6 != 5 { std::fs::write(s.root.join(format!("_global/.state/seat-mood/{seat}.json")), json!({"seat": seat, "word": (["glad", "calm", "stuck"][i % 3]), "rating": ([5, 3, 1, 4][i % 4]), "blocker": if i % 4 == 2 { "the key is gone" } else { "" }, "at": now - 600.0 * (1 + i * 2) as f64}).to_string()).unwrap(); }
    }
    if let Some(out) = std::env::var_os("AGENTS_PICTURES").map(PathBuf::from) {
        std::fs::create_dir_all(&out).unwrap();
        for (w, h) in [(1440, 900), (768, 1024), (390, 844), (360, 740)] {
            for scheme in ["light", "dark"] {
                p.size(w, h);
                p.call("Emulation.setEmulatedMedia", json!({"features": [{"name": "prefers-color-scheme", "value": scheme}]}));
                for (name, press, path) in [("", None, "/seats?show=all&sort=wrong"), ("-opened", Some(".ag-list>details:first-of-type>summary"), "/seats?show=all&sort=wrong"), ("-own", None, "/seats?seat=travel-loans-19")] {
                    p.open(&s.url(path));
                    if let Some(press) = press { assert!(p.mouse(press, true) && p.within(STEP, "document.querySelector('.at')"), "{w}: a press opens the row"); }
                    p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
                    p.picture(&out.join(format!("round3-agents-{w}-{scheme}{name}.png")));
                }
            }
        }
    }
    let mut wrong = Vec::new();
    for (w, h) in [(360, 740), (390, 844), (768, 1024)] {
        p.size(w, h);
        for path in ["/seats?show=active", "/seats?show=help", "/seats?show=all&sort=wrong", "/seats?tab=setup"] {
            p.open(&s.url(path));
            let got = p.js("(() => { const box = e => e.getBoundingClientRect(), chips = document.querySelector('.ag-bar .chips'), row = document.querySelector('.ag-list>details'), sort = document.querySelector('.ag-find .by'); \
                const cut = [...document.querySelectorAll('.ag-list summary>span:is(.n,.wr),.ag-bar .pill')].filter(e => e.scrollWidth > e.clientWidth + 1).map(e => e.textContent); \
                return {line: box(chips).height, tops: new Set([...chips.children].map(e => Math.round(box(e).top))).size, still: getComputedStyle(chips).position + getComputedStyle(chips.parentNode).position, \
                    first: Math.ceil(box(row).bottom), over: box(chips).bottom <= box(row).top, wide: document.documentElement.scrollWidth, sorts: sort.checkVisibility() && sort.options.length, lists: document.querySelectorAll('.tpick').length, cut}; })()");
            eprintln!("FIRST {w} px {path}: {got}");
            let ok = got["line"].as_f64().unwrap() < 50.0 && got["tops"] == json!(1) && got["still"] == json!("staticstatic") && got["first"].as_i64().unwrap() < i64::from(h) / 2 && got["over"] == json!(true)
                && got["wide"].as_i64().unwrap() <= i64::from(w) && got["sorts"] == json!(7) && got["lists"] == json!(0) && got["cut"] == json!([]);
            if !ok { wrong.push(format!("{w} px {path}: {got}")); }
        }
        assert!(wrong.is_empty(), "the presses, the first agent or a word is out of place:\n{}", wrong.join("\n"));

        // One press opens the row at its reason; Enter closes and opens it again.
        p.open(&s.url("/seats?show=all&sort=wrong"));
        let faulty = "document.querySelector('.ag-list>details[data-seat=kitchen-water]')";
        assert!(p.mouse(".ag-list>details[data-seat=kitchen-water] .n", true) && p.within(STEP, &format!("{faulty}.open")), "{w} px: a press opens the row");
        assert!(p.within(STEP, &format!("/safety checks do not run\\. .*so no hook of it runs/.test({faulty}.lastElementChild.textContent)")), "{w} px: why: {}", p.js(&format!("{faulty}.textContent")));
        // The page that refreshes itself leaves that row open, and only that one, at what it says.
        p.js("refresh()");
        assert!(p.is(&format!("document.querySelectorAll('.ag-list>details[open]').length === 1 && {faulty}.open && /safety checks do not run\\./.test({faulty}.lastElementChild.textContent)")), "{w} px: after a refresh: {}", p.js(&format!("{faulty}.outerHTML")));
        for open in [false, true] {
            p.js(&format!("{faulty}.firstElementChild.focus()"));
            p.press("Enter", 13);
            assert!(p.within(STEP, &format!("{faulty}.open === {open}")), "{w} px: Enter turns the row");
        }
        // With script the row is the one stop; the address of its opened part opens it, on the page and as it loads.
        assert!(p.is("[...document.querySelectorAll('.ag-list summary a')].every(a => a.tabIndex === -1)"), "{w} px: a second stop in a row");
        let named = format!("{faulty}.open && {faulty}.querySelector('#at-kitchen-water.at') !== null");
        p.js(&format!("{faulty}.open = false; location.hash = 'at-kitchen-water'"));
        assert!(p.within(STEP, &named), "{w} px: #at-NAME opens its row: {}", p.js(&format!("{faulty}.outerHTML")));
        p.open(&s.url("/seats?seat=kitchen-water"));
        p.open(&s.url("/seats?show=all&sort=wrong#at-kitchen-water"));
        assert!(p.within(STEP, &named), "{w} px: #at-NAME opens its row as the page loads");

        // What he chose, by a press and in the list, stands after a reload of the bare address.
        assert!(p.mouse(".ag-bar .chips a[href*='show=active']", true) && p.within(STEP, "document.readyState === 'complete' && document.documentElement.dataset.tables && location.search.includes('show=active')"));
        p.js("(() => { const by = document.querySelector('.ag-find .by'); by.value = 'mood'; by.dispatchEvent(new Event('change', {bubbles: true})); })()");
        assert!(p.within(STEP, "document.readyState === 'complete' && /show=active.*sort=mood/.test(location.search)"), "{w} px: {}", p.js("location.href"));
        assert!(p.within(STEP, "localStorage['fleet.view:/seats']?.includes('sort=mood')"));
        p.open(&s.url("/seats"));
        assert!(p.within(STEP, "document.querySelector('.ag-find .by').value === 'mood' && document.querySelector('.ag-bar [aria-current]').textContent.startsWith('Active this hour')"), "{w} px: kept: {} {}", p.js("location.href"), p.js("document.querySelector('.ag-bar').innerText"));
        assert_eq!(p.js("[...document.querySelectorAll('header .adv-toggle')].filter(a => a.checkVisibility()).length"), json!(0), "{w} px: Advanced is in the menu, not the header");
    }
}

#[test]
fn every_page_reads_on_a_phone_and_a_tablet() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("every_page_reads_on_a_phone_and_a_tablet") else { return };
    let s = estate("small");
    s.sign_in(&mut p);
    const LOOK: &str = "(() => { const seen = q => [...document.querySelectorAll(q)].filter(e => e.checkVisibility()), said = e => e.textContent.trim().slice(0, 40); return { \
        wide: document.documentElement.scrollWidth - innerWidth, \
        low: seen('main a.pill,main button.pill,main summary').filter(e => e.getBoundingClientRect().height < 23.5).map(said).slice(0, 5), \
        bare: seen('main table:not(.act):not(.boxes) td').filter(e => innerWidth < 761 && e.cellIndex > 0 && !e.dataset.l && said(e) && [...e.closest('table').rows[0].cells].every(c => c.tagName === 'TH') && said(e.closest('table').rows[0].cells[e.cellIndex] || e.closest('table'))).map(said).slice(0, 5) }; })()";
    let mut wrong = Vec::new();
    for (w, h) in [(390, 844), (768, 1024)] {
        p.size(w, h);
        for page in crate::PAGES.iter().filter(|page| page.key != "chat") {
            p.open(&s.url(page.path));
            let at = p.js(LOOK);
            if at["wide"].as_i64().is_none_or(|n| n > 0) || at["low"] != json!([]) || at["bare"] != json!([]) { wrong.push(format!("{w} px {}: {at}", page.path)); }
        }
    }
    assert!(wrong.is_empty(), "pages that do not read on a small screen:\n{}", wrong.join("\n"));
}

#[test]
fn a_phone_is_offered_the_home_screen_and_never_after_a_no() {
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch_with("a_phone_is_offered_the_home_screen_and_never_after_a_no", &[&rule]) else { return };
    let s = estate("small");
    s.sign_in(&mut p);
    p.size(390, 844);
    // The browser's question, faked: a headless browser offers none. True when the card took it over.
    const OFFER: &str = "(() => { const e = Object.assign(new Event('beforeinstallprompt', {cancelable: true}), \
        {prompt: async () => { window.asked = (window.asked || 0) + 1; }, userChoice: Promise.resolve({outcome: 'dismissed'})}); dispatchEvent(e); return e.defaultPrevented; })()";
    const CARD: &str = "document.getElementById('install')";
    const NONE: &str = "!document.getElementById('install')";
    let iphone = |browser: &str| json!({"userAgent": format!("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) {browser} Mobile/15E148 Safari/604.1")});
    let pictures = std::env::var_os("INSTALL_PICTURES").map(PathBuf::from);
    let picture = |p: &mut Page, name: &str| if let Some(out) = &pictures {
        std::fs::create_dir_all(out).unwrap();
        p.picture(&out.join(name));
    };

    // Android: nothing until the browser offers; then a button that opens its question. A no there is for good.
    p.open(&s.url("/on-you"));
    eprintln!("MANIFEST {} {}", p.call("Page.getAppManifest", json!({}))["errors"], p.call("Page.getInstallabilityErrors", json!({})));
    assert!(p.is(NONE), "a card with nothing to offer");
    assert_eq!(p.js(OFFER), json!(true));
    assert!(p.is(CARD), "no card for the offer");
    picture(&mut p, "android.png");
    assert!(p.mouse("#install button", true) && p.within(STEP, &format!("window.asked === 1 && {NONE}")), "the press asks the browser once and ends the card");
    p.open(&s.url("/"));
    p.js(OFFER);
    assert!(p.is(NONE), "offered again after a no to the browser");

    // iPhone: where Share is, in Safari and in another browser; "No thanks" is for good.
    p.js("localStorage.clear()");
    p.call("Emulation.setUserAgentOverride", iphone("CriOS/130.0"));
    p.open(&s.url("/on-you"));
    assert!(p.is(&format!("{CARD}.textContent.includes('Open this page in Safari. Then press Share (it may be in the menu by the address bar)')")), "another browser: {}", p.js("document.body.innerText"));
    p.call("Emulation.setUserAgentOverride", iphone("Version/18.0"));
    p.open(&s.url("/on-you"));
    assert!(p.is(&format!("{CARD}.textContent.includes('Press Share') && !{CARD}.textContent.includes('in Safari')")), "Safari: {}", p.js("document.body.innerText"));
    picture(&mut p, "iphone.png");
    p.open(&s.url("/chat"));
    assert!(p.is(NONE), "the chat page fills the window");
    p.open(&s.url("/seats"));
    assert!(p.mouse("#install button", true) && p.is(NONE), "No thanks takes it away");
    p.open(&s.url("/on-you"));
    assert!(p.is(NONE), "back after No thanks");

    // A wide window is no phone.
    p.js("localStorage.clear()");
    p.size(1440, 900);
    p.open(&s.url("/on-you"));
    assert!(p.is(NONE));
    assert_eq!(p.js(OFFER), json!(false), "the browser's own offer is left alone");

    // Run from the home screen, on either phone: no card, and the header stands as it was after a tap.
    p.size(390, 844);
    for installed in ["Object.defineProperty(navigator, 'standalone', {value: true})", "const media = matchMedia; matchMedia = q => q.includes('standalone') ? {matches: true} : media.call(window, q)"] {
        let script = p.call("Page.addScriptToEvaluateOnNewDocument", json!({"source": installed}));
        p.open(&s.url("/on-you"));
        p.js(OFFER);
        assert!(p.is(NONE), "a card inside the installed app: {installed}");
        let header = p.js("document.querySelector('header').offsetHeight");
        assert!(p.mouse("header .brand", true) && p.within(STEP, "location.pathname === '/' && document.readyState === 'complete'"));
        assert_eq!(p.js("document.querySelector('header').offsetHeight"), header, "the header after a tap");
        p.call("Page.removeScriptToEvaluateOnNewDocument", json!({"identifier": script["identifier"]}));
    }

    p.call("Emulation.setUserAgentOverride", json!({"userAgent": "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36"}));
    p.js("localStorage.clear()");
    let secure = estate_tls("install-plain");
    assert!(secure.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", secure.port);
    secure.sign_in_as_device(&mut p);
    p.open(&secure.at(Door::Device, "/on-you"));
    assert!(p.is(&format!("({CARD}?.textContent || '').includes('This address is not secure') && {CARD}?.querySelector('a.button')?.textContent === 'Open the secure page'")),
        "the plain address names the secure page: {}", p.js("document.body.innerText"));
    let secure_page = format!("https://{HUB}:7443/on-you");
    assert!(p.is(&format!("document.querySelector('#install a.button')?.getAttribute('href') === '{secure_page}'")),
        "the link is the same page on the secure door: {}", p.js("document.querySelector('#install a.button')?.outerHTML"));
    assert!(p.mouse("#install button", true) && p.is(NONE), "No thanks takes it away");
    p.open(&secure.at(Door::Device, "/on-you"));
    assert!(p.is(NONE), "back after No thanks on the plain address");

    let plain = estate("install-plain-off");
    assert!(plain.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", plain.port);
    plain.sign_in_as_device(&mut p);
    p.open(&plain.at(Door::Device, "/on-you"));
    assert!(p.is(NONE), "no secure door configured: no card, no link");
}

/// An agent with a record and one answer in its own transcript.
fn agent(s: &Served, seat: &str, words: &str) {
    let home = s.root.join("homes").join(seat);
    for dir in [home.join("projects/-srv-x"), s.root.join("seats")] { std::fs::create_dir_all(dir).unwrap(); }
    let at = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
    let said = json!({"type": "assistant", "timestamp": at, "message": {"role": "assistant", "content": [{"type": "text", "text": words}]}});
    std::fs::write(home.join(format!("projects/-srv-x/sess-{seat}.jsonl")), format!("{said}\n")).unwrap();
    std::fs::write(s.root.join(format!("seats/{seat}.json")), json!({"seat": seat, "state": "Working", "project": "alpha", "session": format!("sess-{seat}"), "config_home": home}).to_string()).unwrap();
}

#[test]
fn the_nodes_page_fits_every_width_and_its_charts_answer_the_pointer() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("the_nodes_page_fits_every_width_and_its_charts_answer_the_pointer") else { return };
    let s = estate("nodes");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let names = ["box-a", "box-with-a-longer-name", "box-c", "box-d", "box-e", "box-f", "box-g", "box-h"];
    let jobs: Vec<Value> = (0..300).map(|i| { let start = now - 604_000.0 + f64::from(i) * 2000.0; json!([names[0], start, start + 5000.0, 4.0, 8.0, "TEST", "project", 0, 0, 2.0, 1.0, 4.0, "", 12.0, 14.0]) }).collect();
    let samples: Vec<Value> = (0..5000).map(|i| json!([now - 604_000.0 + f64::from(i) * 120.0, 1.0, 20.0, 10.0, 1.0, 50.0, 3.0])).collect();
    let history = json!({
        "schema": "node-history/1", "generated": now, "window_s": 604800, "idle_frac": 0.1,
        "fields": {
            "jobs": ["node", "start", "end", "cores", "mem_gb", "kind", "project", "exit", "running", "used_cores", "used_mem_gb", "held_cores", "claim_class", "cap_cores", "limit_cores"],
            "samples": ["t", "load", "ram_used_gb", "gpu_busy_pct", "gpu_used_gb", "load_pct", "fab_used_cores"]
        },
        "nodes": {"box-a": {"threads": 16, "ram_gb": 64, "cap_cores": 12.0}}, "jobs": jobs, "samples": {"box-a": samples},
    });
    std::fs::create_dir_all(s.root.join("history")).unwrap();
    std::fs::write(s.root.join("history/history.json"), history.to_string()).unwrap();
    let held = json!([{"holder": "somebody", "reason": "a long reason with an_unbroken_word_that_runs_on_and_on_past_any_column", "source": "maint", "cores": 8, "expires_at": now + 3600.0}]);
    let boxes: Vec<Value> = names.iter().map(|n| json!({"host": n, "state": "UP", "budget_cores": 12, "online_cpus": 16, "free": {"cores": 2.0}, "running": {"jobs": 5, "claimed_cores": 10.0, "busy_cores": 6.5}, "probe": {"load": 24.0, "stale_s": 4.0}, "holds": held})).collect();
    let fab = s.root.join("fab");
    std::fs::write(&fab, format!("#!/bin/sh\ncat <<'EOF'\n{}\nEOF\n", json!({"nodes": boxes, "queued": []}))).unwrap();
    std::fs::set_permissions(&fab, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(s.root.join("_global/settings.json"), json!({"chat.owner_names": ["sam"], "stack.fab.capacity_argv": [fab.to_string_lossy(), "capacity", "--json"]}).to_string()).unwrap();

    const TOUCH: &str = "(() => { const seen = [...document.querySelectorAll('.axis .hours b')].map(b => b.getBoundingClientRect()).filter(r => r.width); return [seen.length, seen.some((r, i) => i && r.left < seen[i - 1].right + 3)]; })()";
    for (w, h) in [(1440, 900), (960, 900), (390, 844)] {
        p.size(w, h);
        for range in ["6h", "24h", "3d", "7d"] {
            for path in [format!("/nodes?range={range}&open=box-a"), format!("/nodes?tab=holds&range={range}")] {
                p.open(&s.url(&path));
                assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "{w} px {path}: nothing sideways, not {} px", p.js("document.documentElement.scrollWidth"));
                if path.contains("open") {
                    let axis = p.js(TOUCH);
                    assert!(axis[0].as_u64().is_some_and(|n| n >= 2) && axis[1] == json!(false), "{w} px {path}: the axis reads {axis}");
                }
            }
        }
        for tab in ["queue", "readings"] {
            p.open(&s.url(&format!("/nodes?tab={tab}")));
            assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "{w} px {tab}: nothing sideways");
        }
    }
    p.size(390, 844);
    p.js("localStorage.clear()"); // the boxes opened above are kept by the browser: without this the page replaces itself to open one
    p.open(&s.url("/nodes?range=24h"));
    assert!(
        p.is("document.documentElement.scrollWidth <= innerWidth && document.querySelectorAll('.kpis .kpi').length === 5 && [...document.querySelectorAll('table.boxes .box-row')].every(e => e.getBoundingClientRect().width > innerWidth * 0.85)"),
        "390 px: five KPI cards and full-width box rows (>85% viewport): {}",
        p.js("[...document.querySelectorAll('table.boxes .box-row')].map(e => Math.round(e.getBoundingClientRect().width))")
    );
    // The bare page is one screen: all eight boxes are in sight without scrolling.
    p.size(1440, 900);
    p.js("localStorage.clear()"); // the boxes opened above are kept by the browser and would come back
    p.open(&s.url("/nodes"));
    let foot = p.js("[...document.querySelectorAll('table.boxes .box')].pop().getBoundingClientRect().bottom").as_f64().unwrap();
    assert!(foot <= 900.0, "the last of eight boxes ends at {foot} px");

    if let Some(out) = std::env::var_os("CONSOLE_PICTURES") {
        let out = PathBuf::from(out);
        std::fs::create_dir_all(&out).unwrap();
        for w in [390, 1440] {
            p.size(w, if w < 768 { 844 } else { 900 });
            p.open(&s.url("/nodes"));
            p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
            p.picture(&out.join(format!("nodes-{w}.png")));
        }
    }

    p.open(&s.url("/nodes?open=box-a&range=24h"));
    assert!(p.mouse(".plot[data-from]", false) && p.within(STEP, "document.querySelector('.readout')?.textContent.includes('Cores: ')"), "the pointer reads the charts out: {}", p.js("document.querySelector('.readout')?.textContent"));
    let at = p.js("(() => { const r = document.querySelector('.plot[data-from]').getBoundingClientRect(); return [r.left, r.width, r.top + 20]; })()");
    let (left, wide, y) = (at[0].as_f64().unwrap(), at[1].as_f64().unwrap(), at[2].clone());
    for (kind, x, held) in [("mousePressed", 0.25, 1), ("mouseMoved", 0.4, 1), ("mouseMoved", 0.5, 1), ("mouseReleased", 0.5, 0)] {
        p.call("Input.dispatchMouseEvent", json!({"type": kind, "x": left + wide * x, "y": y, "button": "left", "buttons": held, "clickCount": 1}));
    }
    assert!(p.within(STEP, "document.readyState === 'complete' && new URLSearchParams(location.search).has('from') && document.querySelector('.plot[data-from]')"), "the drag asks for its stretch: {}", p.js("location.search"));
    let span = p.js("(() => { const d = document.querySelector('.plot[data-from]').dataset; return [d.to - d.from, new URLSearchParams(location.search).get('open')]; })()");
    assert!((span[0].as_f64().unwrap() - 21_600.0).abs() < 300.0 && span[1] == json!("box-a"), "a quarter of a day, with the box still open: {span}");
}

/// The screen as it is now at a phone's and a laptop's width, light and dark, when `CONSOLE_PICTURES` names a place for it.
fn both_ways(p: &mut Page, name: &str) {
    let Some(out) = std::env::var_os("CONSOLE_PICTURES").map(PathBuf::from) else { return };
    std::fs::create_dir_all(&out).unwrap();
    for (w, h) in [(390, 844), (1280, 800)] {
        for scheme in ["light", "dark"] {
            p.size(w, h);
            p.call("Emulation.setEmulatedMedia", json!({"features": [{"name": "prefers-color-scheme", "value": scheme}]}));
            p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
            p.picture(&out.join(format!("{name}-{w}-{scheme}.png")));
        }
    }
}

/// An earlier value of a key is put back with one press beside its form, and Undo puts back what stood before that press;
/// both write the value exactly as the settings history holds it.
#[test]
fn he_puts_an_earlier_value_back_with_one_press_and_undoes_it() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("he_puts_an_earlier_value_back_with_one_press_and_undoes_it") else { return };
    let s = estate("put-back");
    let key = "seats.blocking_prompts";
    let limit = "Buy credits to keep going now, or upgrade your plan for more weekly usage.";
    let before = json!(["Do you trust the contents of this directory? => y", "Trust this folder? => option: Yes, I trust this folder", "A permission rule may apply to this command => 1", limit]);
    let named = json!(["Do you trust the contents of this directory?", "Trust this folder?", "A permission rule may apply to this command", limit]);
    let now = json!(["Do you trust the contents of this directory?", "Trust this folder?", "A permission rule may apply to this command", limit, "Do you want to"]);
    let row = |ts: &str, was: &Value, new: &Value| json!({"ts": ts, "product": "fleet", "op": "set", "key": key, "change": [was, new], "who": "seat-one", "why": "example", "project": null}).to_string();
    let (at, ledger) = (s.root.join("_global/settings.json"), s.root.join("_global/settings-changes.jsonl"));
    std::fs::write(&at, json!({"chat.owner_names": ["sam"], key: now}).to_string()).unwrap();
    std::fs::write(&ledger, format!("{}\n{}\n", row("2026-12-23T08:17:36Z", &before, &named), row("2026-12-23T13:31:03Z", &named, &now))).unwrap();
    let kept = || serde_json::from_str::<Value>(&std::fs::read_to_string(&at).unwrap()).unwrap()[key].clone();
    s.sign_in(&mut p);
    p.size(390, 844);
    p.open(&s.url("/settings?q=seats.blocking_prompts&setting=seats.blocking_prompts"));
    both_ways(&mut p, "put-back-closed");
    p.size(390, 844);
    assert!(p.mouse(".earlier details:nth-of-type(2) summary", true), "both earlier values are offered: {}", p.js("document.querySelector('#set').textContent"));
    assert!(p.is("document.querySelector('.earlier details[open]').textContent.includes('This opens up') && document.documentElement.scrollWidth <= innerWidth"));
    both_ways(&mut p, "put-back-open");
    p.size(390, 844);
    p.js("document.querySelector('.earlier details[open] button').scrollIntoView({block: 'center'})");
    both_ways(&mut p, "put-back-press");
    p.size(390, 844);
    assert!(p.mouse(".earlier details[open] button", true) && p.within(STEP, "document.querySelector('.earlier button').textContent.startsWith('Undo')"), "{}", p.js("document.querySelector('main').textContent"));
    assert_eq!(kept(), before);
    both_ways(&mut p, "put-back-done");
    p.size(390, 844);
    assert!(p.mouse(".earlier details[open] button", true) && p.within(STEP, "document.querySelector('.earlier details[open] li').textContent.includes('Now fleet leaves it')"), "{}", p.js("document.querySelector('main').textContent"));
    assert_eq!(kept(), now);
    both_ways(&mut p, "put-back-undone");

    // The form's own Save means the list in its field too: a word another writer put there leaves, and the answer names it.
    let mut other = now.clone();
    other.as_array_mut().unwrap().push(json!("A question of seat-one"));
    let history = std::fs::read_to_string(&ledger).unwrap();
    // That writer's list ends by itself; his press takes the end away too, which the page says before he presses, in the
    // answer, and beside Undo.
    let (end, mut timed) = ("2098-01-01T00:00:00Z", serde_json::from_str::<Value>(&row("2026-12-23T17:31:03Z", &now, &other)).unwrap());
    timed["until"] = json!(end);
    std::fs::write(&ledger, format!("{history}{timed}\n")).unwrap();
    let held = json!({key: {"value": other, "until": end, "prior": now, "prior_present": true}});
    std::fs::write(&at, json!({"chat.owner_names": ["sam"], key: other, "_settings_until": held}).to_string()).unwrap();
    p.open(&s.url("/settings?q=seats.blocking_prompts&setting=seats.blocking_prompts"));
    assert!(p.is("document.querySelector('#set .notice.warn').textContent.startsWith('This value ends ')"), "{}", p.js("document.querySelector('#set').textContent"));
    let year = |of: &str| format!("/, 209[78], /.test(document.querySelector('{of}').textContent)");
    assert!(p.is(&year("#set .notice.warn")), "an end in another year says the year: {}", p.js("document.querySelector('#set .notice.warn').textContent"));
    both_ways(&mut p, "list-ends");
    p.size(390, 844);
    p.js(&format!("document.querySelector('#set textarea').value = {}", json!(now.to_string())));
    let form = "#set [data-write^=setting]";
    assert!(p.mouse(&format!("{form} button"), true) && p.within(STEP, &format!("document.querySelector('{form} output').textContent.includes('Taken out: “A question of seat-one”')")), "{}", p.js("document.querySelector('#set').textContent"));
    assert!(p.is(&format!("document.querySelector('{form} output').textContent.includes('Its end time is gone')")), "{}", p.js("document.querySelector('#set').textContent"));
    assert_eq!(kept(), now);
    both_ways(&mut p, "list-saved");
    p.size(390, 844);
    p.open(&s.url("/settings?q=seats.blocking_prompts&setting=seats.blocking_prompts"));
    assert!(p.is("document.querySelector('.earlier details[open]').textContent.includes('Undo does not bring that end time back') && !document.querySelector('#set').textContent.includes('This value ends ')"), "{}", p.js("document.querySelector('#set').textContent"));
    assert!(p.is(&format!("{} && !/ 20\\d\\d/.test(document.querySelector('.earlier details[open] summary').textContent)", year(".earlier details[open] .sub"))), "a time of this year says none: {}", p.js("document.querySelector('.earlier details[open]').textContent"));
    both_ways(&mut p, "list-saved-undo");
}

#[test]
fn he_changes_a_setting_and_an_agent_where_they_stand() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("he_changes_a_setting_and_an_agent_where_they_stand") else { return };
    let s = estate("in-place");
    std::fs::write(s.root.join("_global/settings.json"), json!({"chat.owner_names": ["sam"], "repeat.enabled": true}).to_string()).unwrap();
    for (seat, state) in [("worker-one", "Working"), ("worker-two", "Asleep"), ("worker-three", "Stuck")] {
        agent(&s, seat, "The gate is green on both machines. I land it next.");
        let path = s.root.join(format!("seats/{seat}.json"));
        let mut rec: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        rec["state"] = json!(state);
        rec["model"] = json!("model-one");
        std::fs::write(&path, rec.to_string()).unwrap();
    }
    s.sign_in(&mut p);
    p.size(390, 844);
    let fits = "document.documentElement.scrollWidth <= innerWidth";
    let answered = |sel: &str| format!("(() => {{ const o = document.querySelector('{sel}'); return o && o.textContent.trim() !== ''; }})()");

    // A setting: its form opens under it with the value it has, and the new value stands there after one press.
    p.open(&s.url("/settings?q=repeat.enabled"));
    both_ways(&mut p, "setting-before");
    p.size(390, 844);
    assert!(p.mouse("a[href*='setting=repeat.enabled#']", true), "repeat.enabled can be changed here");
    assert!(p.within(STEP, "document.readyState === 'complete' && document.querySelector('#set select')"), "the form opens on the page");
    assert_eq!(p.js("location.pathname + ' ' + document.querySelector('#set select').value"), json!("/settings true"));
    assert!(p.is(fits), "the form fits a phone");
    both_ways(&mut p, "setting-form");
    p.size(390, 844);
    p.js("document.querySelector('#set select').value = 'false'");
    assert!(p.mouse("#set [data-write^=setting] button", true) && p.within(STEP, &answered("#set [data-write^=setting] output")), "the press answers in its form");
    assert!(p.is("document.querySelector('#set [data-write^=setting] output').textContent.includes('repeat.enabled') && !document.querySelector('#set [data-write^=setting] output').classList.contains('bad')"), "{}", p.js("document.querySelector('#set output').textContent"));
    assert_eq!(p.js("document.querySelector('#set select').value + ' ' + location.pathname"), json!("false /settings"), "the new value stands where the old one did");
    both_ways(&mut p, "setting-saved");
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(s.root.join("_global/settings.json")).unwrap()).unwrap();
    assert_eq!(kept["repeat.enabled"], json!(false), "{kept}");

    // An agent that is down has one press, and a refusal says why, without a path, and leaves him on that agent.
    p.size(390, 844);
    p.open(&s.url("/seats?seat=worker-two"));
    assert_eq!(p.js("[...document.querySelectorAll('.pane .ag-act button')].map(b => b.textContent).join()"), json!("Model,Resume"));
    assert!(p.mouse(".at [data-act=resume]", true) && p.within(STEP, "document.querySelector('form.ask button')"), "the press says what it will do first");
    both_ways(&mut p, "agent-form");
    p.size(390, 844);
    assert!(p.mouse("form.ask button", true) && p.within(STEP, &answered("form.ask output")));
    let said = p.js("document.querySelector('form.ask output').textContent + ' ' + location.search");
    assert!(said.as_str().unwrap().contains("it is at rest") && said.as_str().unwrap().ends_with("?seat=worker-two"), "{said}");
    assert!(!said.as_str().unwrap().contains("/srv"), "{said}");
    both_ways(&mut p, "agent-refused");

    // One that runs but is stuck offers the restart, never the wake that fleet refuses for a running program.
    p.size(390, 844);
    p.open(&s.url("/seats?seat=worker-three"));
    assert_eq!(p.js("[...document.querySelectorAll('.pane .ag-act button')].map(b => b.textContent).join()"), json!("Model,Rest,Relaunch"));
    both_ways(&mut p, "agent-stuck");

    // One that works is rested with a word from him, from the list, and the list says so.
    p.size(1280, 800);
    p.open(&s.url("/seats?tab=all&state=Working"));
    p.press("Tab", 9);
    p.press("Tab", 9);
    assert!(p.is("document.activeElement.id !== 'menu'"), "{}", p.js("document.activeElement.outerHTML"));
    for menu in [".themes", ".experimental"] {
        let shut = format!("!document.querySelector('{menu}').open");
        p.js(&format!("document.querySelector('{menu}>summary').focus()"));
        p.press("Enter", 13);
        assert!(!p.is(&shut), "{menu} opens with Enter");
        p.press("Escape", 27);
        assert!(p.is(&format!("{shut} && document.activeElement === document.querySelector('{menu}>summary')")), "{menu}: Escape closes it, back on its word");
        assert!(p.mouse(&format!("{menu}>summary"), true) && !p.is(&shut) && p.mouse(".asof", true) && p.is(&shut), "{menu}: a press outside closes it");
    }
    p.js("document.querySelectorAll('main details').forEach(d => d.open = true)");
    // Rested with keys alone, the focus stays on the agent's row over the redraw.
    assert!(p.within(STEP, "document.querySelector('[data-act=rest][data-seat=worker-one]')"));
    p.js("document.querySelector('[data-act=rest][data-seat=worker-one]').focus()");
    p.press("Enter", 13);
    assert!(p.within(STEP, "document.querySelector('form.ask input')"));
    p.type_text("until the move is over");
    p.js("document.querySelector('form.ask button').focus()");
    p.press("Enter", 13);
    assert!(p.within(STEP, &answered(".press-said, form.ask output")));
    assert!(p.within(STEP, "document.activeElement.matches('details[data-seat=worker-one]>summary')"), "{}", p.js("document.activeElement.outerHTML.slice(0, 300)"));
    let said = p.js("document.querySelector('.press-said, form.ask output').textContent");
    assert!(said.as_str().unwrap().starts_with("Rest recorded for worker-one"), "{said}");
    p.open(&s.url("/seats?seat=worker-one&action=archive#act"));
    assert!(p.is("document.querySelector('#act').open && document.querySelector('#act form[data-write^=archive]')"), "an old link opens the form it named");
    both_ways(&mut p, "agent-more");

    // He is here while he presses; what agents go by is another line, and one press changes it.
    p.size(390, 844);
    let card = json!({"id": "c1", "ts": "2026-12-04T03:00:00Z", "kind": "decision", "title": "Which day do we move the machines?", "context": "Both days are free. Thursday leaves a day to put it right.",
        "options": [{"key": "thu", "label": "Thursday", "consequence": "A day is left before the weekend.", "recommended": true}, {"key": "fri", "label": "Friday", "consequence": "One more day to prepare.", "recommended": false}],
        "asker": "worker-one", "refs": [], "source": "cli", "status": "open", "verdict": null, "comments": [], "rev": 1, "revisions": [], "owner_pushed_ts": "2026-12-04T03:00:00Z", "last_updated": "2026-12-04T03:00:00Z", "rev_ts": "2026-12-04T03:00:00Z"});
    let mut next = card.clone();
    next["id"] = json!("c2");
    next["title"] = json!("Which night do we test them?");
    std::fs::write(s.root.join("_global/owner-decisions.jsonl"), format!("{card}\n{next}\n")).unwrap();
    p.open(&s.url("/on-you"));
    // On a phone the Menu stays usable with keys; a card answered with keys leaves the focus on the next one.
    p.js("document.querySelector('.brand').focus()");
    p.press("Tab", 9);
    p.press(" ", 32);
    assert!(p.is("document.activeElement.id === 'menu' && document.querySelector('header nav').checkVisibility()"), "{}", p.js("document.activeElement.outerHTML"));
    p.press(" ", 32);
    let first = p.js("(() => { const b = document.querySelector('main .card[data-id] [data-decide=verdict]'); b.focus(); return b.closest('.card').dataset.id; })()");
    let other = if first == json!("c1") { "c2" } else { "c1" };
    p.press("Enter", 13);
    assert!(p.within(STEP, &format!("document.activeElement.dataset.id === '{other}'")), "{} {}", p.js("document.activeElement.outerHTML.slice(0, 300)"), p.js("document.querySelector('main').textContent"));
    assert!(p.is("document.body.textContent.includes('You are here, and agents know it.')"), "{}", p.js("document.querySelector('main').textContent"));
    both_ways(&mut p, "decision");
    p.size(390, 844);
    assert!(p.mouse("form[data-write=posture] button", true) && p.within(STEP, "document.body.textContent.includes('You are here. The record still says you are away.')"), "{}", p.js("document.querySelector('form[data-write=posture]').textContent"));
    both_ways(&mut p, "decision-away");
    assert!(p.is("[...document.querySelectorAll('main :is(button,a.button)')][0].textContent !== 'Sign out'"), "the way out is not the first press of the page");

    // A chat post, for the pictures: the room holds its own box (the conversation tests press it).
    p.open(&s.url("/chat/alpha"));
    both_ways(&mut p, "chat");

    p.size(390, 844);
    p.call("Network.setCacheDisabled", json!({"cacheDisabled": true}));
    // Lose the bootstrap itself. Observe the browser's decision after the handler, stopping a native GET even on red.
    p.call("Network.setBlockedURLs", json!({"urls": ["*console_push.js*"]}));
    p.open(&s.url("/seats?seat=worker-three&action=rest"));
    assert!(p.within(STEP, "document.readyState === 'complete' && !window.press && document.querySelector('#act input[name=because]')"));
    // An older page can also import the row action without the bootstrap.
    p.js("import('/console_seats.js').then(m => m.open(document.querySelector('.at [data-act=rest]')))");
    assert!(p.within(STEP, "document.querySelector('form.ask input')"));
    for selector in ["#act input[name=because]", "form.ask input"] {
        let result = p.js(&format!(r#"(() => {{
            const i = document.querySelector('{selector}'), f = i.form;
            i.value = 'out until Monday';
            let stopped;
            f.addEventListener('submit', e => {{ stopped = e.defaultPrevented; e.preventDefault(); }}, {{once:true}});
            f.querySelector('button').click();
            return [stopped, i.value, f.querySelector('output').textContent];
        }})()"#));
        assert_eq!(result, json!([true, "out until Monday", "Try again."]), "{selector}");
    }
    p.call("Network.setBlockedURLs", json!({"urls": ["*console_press.js*"]}));
    p.open(&s.url("/seats?seat=worker-three"));
    assert!(p.mouse(".at [data-act=rest]", true) && p.within(STEP, "document.querySelector('form.ask input')"));
    p.type_text("out until Monday");
    let busy = p.js("(() => { const b = document.querySelector('form.ask button[data-busy]'); b.click(); const was = b.disabled + ' ' + b.textContent; document.querySelector('.at [data-act=rest]').click(); return was; })()");
    assert_eq!(busy, json!("true Resting…"), "busy before anything is fetched");
    assert!(p.within(STEP, "document.querySelector('form.ask output')?.textContent.startsWith('No answer from fleet')"), "{}", p.js("document.querySelector('main').textContent"));
    assert_eq!(p.js("document.querySelector('form.ask input').value"), json!("out until Monday"));
    p.call("Network.setBlockedURLs", json!({"urls": []}));
    assert!(p.mouse("form.ask button[data-busy]", true) && p.within(STEP, "[...document.querySelectorAll('.press-said, form[data-press] output')].some(o => o.checkVisibility() && o.textContent.startsWith('Rest recorded for worker-three'))"), "the press works once the line is back: {}", p.js("document.querySelector('main').textContent"));
    let word = "document.querySelector('form.ask input')?.value";
    p.open(&s.url("/seats?seat=worker-three"));
    assert!(p.mouse(".at [data-act=rest]", true) && p.within(STEP, "document.querySelector('form.ask input')"));
    p.type_text("out until Friday");
    p.js("refresh()");
    assert_eq!(p.js(word), json!("out until Friday"), "the form keeps its words over a refresh");
    p.js("document.querySelector('form.ask').remove(); document.querySelector('form[data-seat] textarea').value = 'are you there'");
    p.call("Network.clearBrowserCookies", json!({}));
    p.js("refresh()");
    assert_eq!(p.js("document.querySelector('form[data-seat] textarea')?.value"), json!("are you there"), "a signed-out page is not drawn over his");
    assert_eq!(p.js("document.querySelector('#lost')?.textContent"), json!("You are signed out. Sign in again."));

}

// danger: stuck: an agent waits at a question in its window and the page he reads on his phone does not show it.
#[test]
fn a_question_in_an_agents_window_is_read_on_a_phone() {
    // skip-vacuity-allow: as above, never in a fab job
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    let Some(mut p) = Page::launch_with("a_question_in_an_agents_window_is_read_on_a_phone", &[&rule]) else { return };
    let s = estate("window-asks");
    let since = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64() - 90.0;
    let ask = |seat: &str, words: &str| fleetd_seats::healthtick::PaneQuestion { seat: seat.into(), words: words.into(), since, choices: Vec::new() };
    let option = |label: &str, more: &str, offered| fleetd_seats::cliprompt::Choice { label: label.into(), more: more.into(), offered };
    *s.panes.lock().unwrap() = fleetd_seats::healthtick::PaneQuestions {
        waiting: vec![ask("worker-one", "Which day do we move the machines? Both days are free, and Thursday leaves a day to put it right."), ask("worker-two", "Do you trust the files in this folder?")],
        unread: vec!["worker-three".into()],
    };
    s.panes.lock().unwrap().waiting[0].choices = vec![option("Thursday (Recommended)", "A day is left before the weekend.", true), option("Friday", "One more day to prepare.", true), option("Type something.", "", false)];
    s.sign_in_as_device(&mut p);
    p.size(390, 844);
    p.open(&s.url("/on-you"));
    assert_eq!(p.js("[...document.querySelectorAll('[data-pane]')].map(c => c.dataset.pane).join()"), json!("worker-one,worker-two"));
    assert!(p.is("document.documentElement.scrollWidth <= innerWidth && document.querySelector('.lead').textContent === '2 things need you: 2 questions to answer.'"), "{}", p.js("document.querySelector('main').textContent"));
    assert!(p.is("!document.querySelector('[data-pane] button')"), "the hub's own address answers for nobody");
    // On his own device the options of the plain question are buttons; a press answers it and it leaves the page.
    assert!(s.tailnet_door(), "the tailnet door opens on {HUB_AT}:{}", s.port);
    p.open(&s.at(Door::Device, "/on-you"));
    assert!(p.is("!document.querySelector('#owner-device-sign-in')"), "his device is signed in from the start, with no press to make: {}", p.js("document.querySelector('main').textContent"));
    assert!(p.within(STEP, "document.readyState === 'complete' && document.querySelector('[data-pane] button')"), "{}", p.js("document.querySelector('main').textContent"));
    assert_eq!(p.js("[...document.querySelectorAll('[data-pane] button')].map(b => b.value).join()"), json!("Thursday (Recommended),Friday"));
    assert!(p.is("document.documentElement.scrollWidth <= innerWidth"));
    both_ways(&mut p, "window-asks");
    p.size(390, 844);
    let asked = s.panes.lock().unwrap().clone();
    assert!(p.mouse("[data-pane] button[value=Friday]", true) && p.within(STEP, "document.querySelector('.press-said')?.textContent === 'worker-one has your answer: Friday.' && document.querySelectorAll('[data-pane]').length === 1"), "{}", p.js("document.querySelector('main').textContent"));
    *s.panes.lock().unwrap() = asked;
    p.open(&s.url("/"));
    assert!(p.is("document.querySelector('main').textContent.includes('2 things need you. First:')"), "{}", p.js("document.querySelector('main').textContent"));
    *s.panes.lock().unwrap() = Default::default();
    p.open(&s.url("/on-you"));
    assert!(p.is("!document.querySelector('[data-pane]') && document.querySelector('main').textContent.includes('Nothing needs you right now.')"), "{}", p.js("document.querySelector('main').textContent"));
}

/// Each press says what it does and answers at the agent it was made on, in sight.
#[test]
fn a_press_far_down_the_list_answers_at_that_agent_in_plain_words() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_press_far_down_the_list_answers_at_that_agent_in_plain_words") else { return };
    let s = estate("answers");
    for i in 10..32 { agent(&s, &format!("worker-{i}"), "The gate is green on both machines. I land it next."); }
    s.sign_in(&mut p);
    // The answer, its place after the agent's own row or heading, and all of it on the screen.
    let at = |seat: &str| format!("(() => {{ const o = [...document.querySelectorAll('main [role=status]')].find(o => o.textContent.trim()), r = o?.getBoundingClientRect(), \
        by = o?.previousElementSibling; return o && r.height > 0 && r.top >= document.querySelector('.bar').getBoundingClientRect().bottom - 1 && r.bottom <= innerHeight + 1 \
        && (by?.dataset.seat === '{seat}' || by?.closest('details[data-seat],.pane')?.dataset.seat === '{seat}'); }})()");
    let answer = "[...document.querySelectorAll('main [role=status]')].map(o => o.textContent.trim()).filter(Boolean).join('|')";
    // Said when the answer is not at its place: where it stood, and how often the list was drawn anew since the page opened.
    let facts = "(() => { const o = [...document.querySelectorAll('main [role=status]')].find(o => o.textContent.trim()), r = o?.getBoundingClientRect(), by = o?.previousElementSibling; \
        return JSON.stringify({top: r?.top, bottom: r?.bottom, height: r?.height, innerHeight, bar: document.querySelector('.bar').getBoundingClientRect().bottom, scrollY, page: document.documentElement.scrollHeight, \
        before: by && by.tagName + '.' + by.className + ' of ' + (by.dataset.seat || by.closest('[data-seat]')?.dataset.seat), drawn: window.drawn}); })()";
    let count = "window.drawn = []; new MutationObserver(all => { for (const m of all) for (const n of m.addedNodes) if (n.id || n.matches?.('main>*,.ag-list,.press-said')) window.drawn.push((n.id || n.className || n.tagName) + ' ' + Math.round(performance.now()) + ' y' + Math.round(scrollY)); }).observe(document.querySelector('main'), {childList: true, subtree: true})";
    // The opened row's part comes anew after the answer is said; only then is its place settled.
    let settled = "window.drawn.slice(window.drawn.findIndex(d => d.startsWith('press-said')) + 1).some(d => d.startsWith('at-'))";
    for page in ["/seats", "/seats?show=all&sort=agent"] {
        p.size(390, 844);
        p.open(&s.url(page));
        p.js(count);
        assert!(p.mouse("details[data-seat=worker-31]>summary", true), "a press on its row opens it");
        assert!(p.within(STEP, "document.querySelector('[data-act=relaunch][data-seat=worker-31]')") && p.mouse("[data-act=relaunch][data-seat=worker-31]", true) && p.within(STEP, "document.querySelector('form.ask button')"), "{page}");
        // His coming back to the tab draws the list anew (console.js refresh), and the opened row's part is asked again.
        let redraw = "(async () => { window.was = document.querySelector('details[data-seat=worker-31]'); await refresh(); })()";
        p.js(redraw);
        assert!(p.within(STEP, "document.querySelector('details[data-seat=worker-31] form.ask button')"), "{page}: the open question stays at the agent over a redraw");
        assert!(p.is("/new process/.test(document.querySelector('form.ask').textContent) && /same conversation/.test(document.querySelector('form.ask').textContent)"),
            "{page}: a relaunch keeps the conversation, and says so before the press: {}", p.js("document.querySelector('form.ask').textContent"));
        assert!(p.mouse("form.ask button", true) && p.within(STEP, "!document.querySelector('form.ask')"), "{page}");
        assert!(p.within(STEP, &at("worker-31")), "{page}: the answer stands at the agent, in sight: {} {}", p.js(answer), p.js(facts));
        assert!(p.within(STEP, settled) && p.is(&at("worker-31")), "{page}: the answer is still there when the row's part has come anew: {} {}", p.js(answer), p.js(facts));
        assert!(p.js(answer).as_str().unwrap().contains("same conversation"), "{page}: {}", p.js(answer));
        p.js(redraw);
        assert!(p.within(STEP, "document.querySelector('details[data-seat=worker-31]') !== window.was && document.querySelector('details[data-seat=worker-31] p.ag-act')"), "{page}: the opened row is drawn anew");
        assert!(p.is(&at("worker-31")) && p.js(answer).as_str().unwrap().contains("same conversation"), "{page}: the answer stays at the agent over a redraw: {} {}", p.js(answer), p.js(facts));
        both_ways(&mut p, if page == "/seats" { "relaunch-answer-now" } else { "relaunch-answer-all" });
    }

    // Pressed on the second row, the answer stands under that row, not under the list.
    p.size(1280, 800);
    // The sort kept from above would draw /seats anew after it loads, under the press (console_table.js).
    p.js("localStorage.clear()");
    p.open(&s.url("/seats"));
    p.js(count);
    let second = p.js("document.querySelectorAll('.ag-list>details')[1].dataset.seat").as_str().unwrap().to_owned();
    assert!(p.mouse(&format!("details[data-seat={second}]>summary"), true) && p.within(STEP, &format!("document.querySelector('[data-act=relaunch][data-seat={second}]')")), "the second row opens: {}", p.js(&format!("[location.href, document.readyState, document.querySelector('details[data-seat={second}]')?.outerHTML.slice(0, 600)].join(' ')")));
    assert!(p.mouse(&format!("[data-act=relaunch][data-seat={second}]"), true) && p.within(STEP, "document.querySelector('form.ask button')"));
    assert!(p.mouse("form.ask button", true) && p.within(STEP, "!document.querySelector('form.ask')"));
    assert!(p.within(STEP, &at(&second)), "the answer stands at the second row: {} {}", p.js(answer), p.js(facts));
    assert!(p.within(STEP, settled) && p.is(&at(&second)), "still at the second row once its part has come anew: {} {}", p.js(answer), p.js(facts));
    assert!(p.is("[...document.querySelectorAll('main [role=status]')].find(o => o.textContent.trim()).closest('.ag-list>details').nextElementSibling?.matches('details[data-seat]')"), "the other rows follow it");
    both_ways(&mut p, "relaunch-answer-second");
    p.size(390, 844);
    p.open(&s.url("/seats?tab=all"));
    p.js("document.querySelectorAll('main details').forEach(d => d.open = true)");
    // Every row just opened asks for its part, and each that comes in moves the rows under it: a press aimed while one is on
    // its way lands on what moved there.
    assert!(p.within(STEP, "[...document.querySelectorAll('.ag-list>details')].every(d => d.querySelector(':scope>div[id]:not(:has([data-part-wait]))'))"), "every opened row has its part");

    // All agents opens the form that renames, and the rename answers in one line; what the verb printed is folded.
    p.size(390, 844);
    assert!(p.within(STEP, "document.querySelector(\"details[data-seat=worker-31] a[href$='action=rename#rename']\")") && p.mouse("details[data-seat=worker-31] a[href$='action=rename#rename']", true), "All agents offers Rename beside the others");
    let field = "document.querySelector('form[data-write^=\"rename:\"] input[name=new]')";
    assert!(p.within(STEP, &format!("document.readyState === 'complete' && {field}")));
    assert!(p.within(STEP, &format!("(() => {{ const r = {field}.getBoundingClientRect(); return r.top > 0 && r.bottom < innerHeight; }})()")), "the form he asked for is in sight");
    p.js(&format!("{field}.value = 'worker-99'"));
    assert!(p.mouse("form[data-write^='rename:'] button[value=false]", true));
    assert!(p.within(STEP, "document.querySelector('form[data-write^=\"rename:\"] output').textContent.startsWith('worker-31 would become worker-99.')"), "{}", p.js(answer));
    assert!(s.root.join("seats/worker-31.json").is_file(), "a look renames nothing");
    assert_eq!(p.js(&format!("{field}.value")), json!("worker-99"), "a look keeps the name he typed");
    both_ways(&mut p, "rename-preview");
    p.size(390, 844);
    assert!(p.mouse("form[data-write^='rename:'] button[value=true]", true) && p.within(STEP, &at("worker-99")), "the answer stands at the agent under its new name: {} {}", p.js(answer), p.js(facts));
    let said = p.js("(() => { const o = document.querySelector('main .press-said'), d = o.querySelector('details'); return [o.firstChild.textContent, d && !d.open, d?.textContent.includes('/srv/x/keys')]; })()");
    assert_eq!(said, json!(["worker-31 is now worker-99. 2 open tasks, its key and its rooms moved.", true, true]));
    both_ways(&mut p, "rename-answer");
}

/// Every other form stands on the page of its subject: it opens there, fits a phone, and one pressed there answers there.
#[test]
fn every_form_opens_on_the_page_of_its_subject_and_fits_a_phone() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("every_form_opens_on_the_page_of_its_subject_and_fits_a_phone") else { return };
    let s = estate("forms");
    s.sign_in(&mut p);
    let mut wrong = Vec::new();
    for (path, holds) in [
        ("/capacity?tab=seats&cap=seat-one", true), ("/capacity?tab=accounts&declare=1", true), ("/capacity?tab=accounts&account=", true), ("/capacity?tab=accounts&homes=1", true),
        ("/capacity?tab=accounts&codex-reset=none", false), ("/projects?project=alpha", true), ("/models?model=model-one", true), ("/models?proposal=0%7Cmodel-one%7Cserving%7C2026-12-28T10:00:00Z", true),
        ("/sessions?tray=ab12cd34,ef56ab78", true), ("/sessions?session=ab12cd34", true), ("/work?task=task%2F1", false), ("/work?force=task%2F1", false),
        ("/actuators?toggle=mood", true), ("/actuators?dial=1", true), ("/actuators?modules=1", false), ("/actuators?piece=none", false), ("/configs?skill=none", false), ("/configs?config=none", false),
        ("/on-you?store=1", false), ("/health?reboot=1", true), ("/seats?furlough=1", false),
    ] {
        p.size(390, 844);
        p.open(&s.url(path));
        let at = p.js("(() => { const f = document.querySelector('#form'); return {there: !!f, forms: f ? f.querySelectorAll('form[data-press]').length : 0, wide: document.documentElement.scrollWidth - innerWidth, said: f ? f.textContent.trim().slice(0, 160) : ''}; })()");
        if at["there"] != json!(true) || at["wide"].as_i64().is_none_or(|n| n > 0) || (holds && at["forms"].as_i64() == Some(0)) { wrong.push(format!("{path}: {at}")); }
        p.js("document.querySelector('#form')?.scrollIntoView()");
        both_ways(&mut p, &format!("form-{}", path.split('?').nth(1).unwrap_or("").rsplit('&').next().unwrap_or("").split('=').next().unwrap_or("")));
    }
    assert!(wrong.is_empty(), "forms that are not on their page, or run off a phone:\n{}", wrong.join("\n"));

    p.size(390, 844);
    p.open(&s.url("/capacity?tab=seats&cap=seat-one"));
    p.js("document.querySelector('#form input[name=n]').value = '3'");
    assert!(p.mouse("#form form button", true));
    assert!(p.within(STEP, "document.querySelector('#form output')?.textContent.trim()"), "the press answers in its form");
    assert_eq!(p.js("document.querySelector('#form input[name=n]').value + ' ' + location.pathname + ' ' + document.querySelector('#form output').classList.contains('bad')"), json!("3 /capacity false"), "{}", p.js("document.querySelector('#form').textContent"));
}

/// A theme is chosen in the menu by anybody, signed in or not, and every page after it wears it.
#[test]
fn a_theme_chosen_in_the_menu_is_kept_on_every_page() {
    let Some(mut p) = Page::launch("a_theme_chosen_in_the_menu_is_kept_on_every_page") else { return };
    let s = estate("theme");
    p.size(1440, 900);
    let look = "(() => { const c = getComputedStyle(document.documentElement); return ['--bg', '--card', '--accent'].map(k => c.getPropertyValue(k)).join(); })()";
    p.open(&s.url("/chat"));
    let mut seen = vec![p.js(look)];
    let links = p.js("[...document.querySelectorAll('.themes a')].map(a => a.getAttribute('href'))");
    for link in links.as_array().unwrap().iter().skip(1) {
        p.open(&s.url(&format!("/chat{}", link.as_str().unwrap())));
        p.open(&s.url("/seats"));
        let look = p.js(look);
        assert!(!seen.contains(&look), "{link}: the next page wears it too, and it is like no other: {look}");
        seen.push(look);
    }
    assert!(seen.len() > 2, "the menu lists the themes: {links}");
    // On a phone they stand beside the open menu.
    p.size(390, 844);
    p.open(&s.url("/chat"));
    assert!(p.mouse("#menu + label", true) && p.mouse(".themes summary", true) && p.mouse(".themes a.on", false), "390 px: the themes open from the menu");
    assert!(p.is("document.documentElement.scrollWidth <= innerWidth && document.querySelector('.themes .drop').getBoundingClientRect().left >= 0"), "390 px: nothing off the side");
}

// danger: money: a walk's press writes on the owner's console
#[test]
fn a_walks_press_names_the_dead_and_writes_nothing() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(p) = Page::launch("a_walks_press_names_the_dead_and_writes_nothing") else { return };
    const PLANT: &str = r#"<!doctype html><meta charset="utf-8"><title>plant</title><main>
        <button id="dead" onclick="void 0">Dead</button><button id="live" onclick="this.textContent='Done'">Live</button>
        <details id="throws" ontoggle="null.x"><summary>Throwing</summary><p>words</p></details>
        <details id="nothing"><summary>Hollow</summary><div></div></details>
        <details id="good"><summary>Good</summary><button id="inside" onclick="navigator.sendBeacon('/w/beacon','x')">Beacon</button></details>
        <form method="post" action="/w/form"><button>Form</button></form>
        <form method="post" action="/w/tab" target="_blank" rel="noopener"><button>Form in a tab</button></form>
        <form method="post" action="/w/named" target="other"><button>Form in a named tab</button></form>
        <button onclick="fetch('/w/fetch',{method:'POST'}).then(r=>r.json())">Fetch</button>
        <button onclick="open('/child')">Window</button>
        <button onclick="new SharedWorker('/worker.js')">Shared worker</button>
        <button onclick="new WebSocket('ws://'+location.host+'/w/socket').onopen=e=>e.target.send('x')">Socket</button>
        <button onclick="confirm('Sure?')">Ask</button><button onclick="location='/elsewhere'">Leave</button></main>"#;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&asked);
    // The test process ends this server with itself.
    std::thread::spawn(move || for conn in listener.incoming() {
        let (Ok(mut conn), log) = (conn, Arc::clone(&log)) else { break };
        std::thread::spawn(move || {
            let mut part = [0u8; 4096];
            let n = read_piece(&mut conn, &mut part);
            let head = String::from_utf8_lossy(&part[..n]);
            let Some(line) = head.lines().next() else { return };
            log.lock().unwrap().push(line.to_owned());
            let (kind, body) = if line.contains("/worker.js") { ("text/javascript", "fetch('/w/worker',{method:'POST'})") }
                else if line.contains("/child") { ("text/html", "<script>fetch('/w/child',{method:'POST'})</script>") } else { ("text/html", PLANT) };
            let _ = write!(conn, "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        });
    });

    let mut found = Vec::new();
    let done = presses::press_pages(Ok((p._browser, p.port)), port, 1440, &["/plant"], presses::Bound::default(), &mut found);
    let named: Vec<(&str, &str)> = found.iter().map(|f| (f["rule"].as_str().unwrap(), f["selector"].as_str().unwrap_or(""))).collect();
    let want = [("control-throws", "#throws > summary"), ("dead-control", "#dead"), ("empty-fold", "#nothing > summary")];
    assert_eq!(named.iter().copied().collect::<std::collections::BTreeSet<_>>(), want.into(), "{found:#?}\n{done}");
    assert_eq!((&done["pressed"], &done["folds"], &done["past_bound"]), (&json!(15), &json!(3), &json!(0)), "{done}");
    let stopped = done["writes_stopped"].as_object().unwrap();
    assert!(["form", "tab", "named", "fetch", "beacon"].iter().all(|w| stopped.contains_key(&format!("POST http://127.0.0.1:{port}/w/{w}"))), "each was pressed, and stopped in the browser: {done}");
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    assert!(asked.iter().any(|l| l.contains("/elsewhere")), "a press that reads is let through: {asked:?}");
    assert!(asked.iter().all(|l| l.starts_with("GET ") && !l.contains("/w/")), "a press wrote: {asked:?}");

    // Past the bound: counted and said.
    let (mut found, p) = (Vec::new(), Page::launch("the bound").unwrap());
    let done = presses::press_pages(Ok((p._browser, p.port)), port, 1440, &["/plant"], presses::Bound { a_page: 2, whole: STEP }, &mut found);
    assert!(done["past_bound"] == 13 && found.iter().any(|f| f["rule"] == "press-unfinished"), "{done} {found:?}");
}

// danger: reached-people: the limit stands where he does not look and free places stand idle unchanged
#[test]
fn a_limit_is_changed_where_the_helpers_are_read() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("a_limit_is_changed_where_the_helpers_are_read") else { return };
    let s = estate("limit");
    agent(&s, "worker-one", "The gate is green on both machines. I land it next.");
    let at = s.root.join("seats/worker-one.json");
    let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&at).unwrap()).unwrap();
    (record["running"], record["cap"], record["family"]) = (json!(5), json!(8), json!("claude"));
    std::fs::write(&at, record.to_string()).unwrap();
    p.open(&s.url("/seats?seat=worker-one&cap=worker-one"));
    assert!(p.is("!document.querySelector('#form') && !document.querySelector('a[href*=\"cap=\"]')"), "without a sign-in there is nothing to press");
    s.sign_in(&mut p);
    let pages = [("row", "/seats"), ("agent", "/seats?seat=worker-one")];
    // Every picture is taken before the first check, so a run that fails still shows what stood.
    if let Some(out) = std::env::var_os("LIMIT_PICTURES").map(PathBuf::from) {
        std::fs::create_dir_all(&out).unwrap();
        for w in [390, 960] {
            p.size(w, 844);
            for (name, path) in pages.into_iter().chain([("family", "/capacity?tab=seats&family-cap=claude"), ("form", "/seats?seat=worker-one&cap=worker-one")]) {
                p.open(&s.url(path));
                p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
                p.picture(&out.join(format!("limit-{name}-{w}.png")));
            }
        }
    }
    let change = r#"a[href*="cap=worker-one"]"#;
    for w in [390, 960] {
        p.size(w, 844);
        for (name, path) in pages {
            p.open(&s.url(path));
            if name == "row" { assert!(p.mouse("details[data-seat=worker-one]>summary", true), "a press opens the row"); }
            assert!(p.within(STEP, "[...document.querySelectorAll('.hl')].some(e => e.checkVisibility() && e.textContent.includes('5 of 8 helpers'))"), "{name} {w}: the helpers read: {}", p.js("document.querySelector('main').textContent"));
            assert!(p.mouse(change, true) && p.within(STEP, "document.querySelector('#form input[name=n]')"), "{name} {w}: Change opens the form");
            assert!(p.is("location.pathname === '/seats' && document.documentElement.scrollWidth <= innerWidth"), "{name} {w}: on the page he was on");
            p.js("document.querySelector('#form input[name=n]').value = '3'");
            assert!(p.mouse("#form form button", true) && p.within(STEP, "document.querySelector('#form output')?.textContent.trim()"), "{name} {w}: the press answers in its form");
            assert!(p.is("!document.querySelector('#form output').classList.contains('bad') && location.pathname === '/seats'"), "{name} {w}: {}", p.js("document.querySelector('#form').textContent"));
            let back = p.js("document.querySelector('#form > p.sub a').getAttribute('href')");
            assert_eq!(back, json!(path), "{name} {w}: Close goes back where he was");
        }
    }
    assert!(std::fs::read_to_string(s.root.join("_global/settings.json")).unwrap().contains("worker-one=3"), "the limit is his now");
}

// danger: reached-people: free places stand idle beside waiting tasks and no page says so
#[test]
fn why_places_stand_free_is_read_beside_the_helpers() {
    // skip-vacuity-allow: as above, never in a fab job
    let Some(mut p) = Page::launch("why_places_stand_free_is_read_beside_the_helpers") else { return };
    let root = new_root("idle");
    std::fs::create_dir_all(&root).unwrap();
    let soon = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() + 3.0 * 86_400.0;
    let row = |seat: &str, places: Value| json!({"seat": seat, "live": "Working", "running": 2, "cap": 8, "free_places": places});
    let board = json!({"at": 1.0, "projects": {"alpha": {"seats": [
        row("worker-waits", json!({"running": 2, "free": 6, "tasks": 9, "start": 4, "idle": true, "held": null})),
        row("worker-done", json!({"running": 2, "free": 6, "tasks": 0, "start": 0, "idle": false, "held": null})),
        row("worker-held", json!({"running": 2, "free": 0, "tasks": 3, "start": 3, "idle": false, "held": {"places": 6, "why": "empty", "until": soon, "most": 1}})),
        row("worker-paced", json!({"running": 2, "parked": 1, "free": 2, "tasks": 0, "start": 0, "idle": false, "held": {"places": 4, "why": "pace", "until": null, "most": 4}})),
        row("worker-unread", json!({"unread": "the pace of its account"})),
    ]}}});
    std::fs::write(root.join("board.json"), board.to_string()).unwrap();
    let s = estate_over(root);
    let names = ["worker-waits", "worker-done", "worker-held", "worker-paced", "worker-unread"];
    for seat in names {
        agent(&s, seat, "The gate is green on both machines. I land it next.");
        let at = s.root.join(format!("seats/{seat}.json"));
        let mut record: Value = serde_json::from_str(&std::fs::read_to_string(&at).unwrap()).unwrap();
        (record["running"], record["cap"], record["family"]) = (json!(2), json!(8), json!("claude"));
        std::fs::write(&at, record.to_string()).unwrap();
    }
    // Two draws, so that a board asked for by the first would stand on the second.
    for _ in 0..2 {
        p.open(&s.url("/seats"));
        assert!(p.is("!!document.querySelector('.hp') && !/free|account/.test(document.querySelector('main').textContent)"), "signed out it says no more: {}", p.js("document.querySelector('main').textContent"));
    }
    s.sign_in(&mut p);
    // The first draw never waits for the board; it is read behind it.
    let told = (0..200).any(|_| { p.open(&s.url("/seats?seat=worker-waits")); p.is("!!document.querySelector('.fp')") });
    assert!(told, "the board never arrived: {}", p.js("document.querySelector('main').textContent"));
    if let Some(out) = std::env::var_os("IDLE_PICTURES").map(PathBuf::from) {
        std::fs::create_dir_all(&out).unwrap();
        for w in [390, 960, 1440] {
            p.size(w, 844);
            for (name, path) in [("now".to_owned(), "/seats".to_owned()), ("home".to_owned(), "/".to_owned())].into_iter().chain(names.map(|n| (n.to_owned(), format!("/seats?seat={n}")))) {
                p.open(&s.url(&path));
                p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
                p.picture(&out.join(format!("idle-{name}-{w}.png")));
            }
        }
    }
    for w in [390, 960, 1440] {
        p.size(w, 844);
        p.open(&s.url("/seats"));
        p.js("document.querySelectorAll('.ag-list>details').forEach(d => { d.open = true; })");
        assert!(p.within(STEP, "document.querySelector('.at') && !document.querySelector('[data-part-wait]')"), "{w}: every opened row holds its part");
        let cell = |p: &mut Page, seat: &str| p.js(&format!("document.querySelector('[data-seat=\"{seat}\"] .hl').textContent")).as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(cell(&mut p, "worker-waits").contains("6 places free, 4 tasks waiting"), "{w}: {}", cell(&mut p, "worker-waits"));
        assert!(p.is("document.querySelectorAll('.fp.warn').length === 1 && document.documentElement.scrollWidth <= innerWidth"), "{w}: only work that waits warns, and nothing runs off the side");
        assert!(cell(&mut p, "worker-done").contains("6 places free, no task waiting"), "{w}: {}", cell(&mut p, "worker-done"));
        assert!(cell(&mut p, "worker-held").contains("6 places held: its account is empty until "), "{w}: {}", cell(&mut p, "worker-held"));
        assert!(cell(&mut p, "worker-paced").contains("2 places free now, no task waiting"), "{w}: {}", cell(&mut p, "worker-paced"));
        assert!(cell(&mut p, "worker-unread").contains("free places not read: the pace of its account did not read"), "{w}: not read is said, not claimed: {}", cell(&mut p, "worker-unread"));
        for (seat, says) in [("worker-waits", "6 places free, 4 tasks waiting"), ("worker-paced", "4 more held: its account must last until it refills, 4 helpers at most now, 1 of its helpers only waits for a machine and takes no place"), ("worker-unread", "free places not read: the pace of its account did not read")] {
            p.open(&s.url(&format!("/seats?seat={seat}")));
            assert!(p.is(&format!("document.querySelector('.hl').textContent.includes({says:?})")), "{w} {seat}: {}", p.js("document.querySelector('.hl').textContent"));
        }
        p.open(&s.url("/"));
        let home = p.js("document.querySelector('.going')?.innerText ?? ''");
        let home = home.as_str().unwrap();
        assert!(!home.contains("no task waiting") && !home.contains("held:"), "{w}: Home tells only of work that waits: {home}");
        if home.contains("worker-waits") { assert!(home.contains("6 places free, 4 tasks waiting"), "{w}: {home}"); }
    }
}

#[test]
fn by_place_tab_groups_machines_quiet_first_and_fits_390_and_1440() {
    // skip-vacuity-allow: real-browser check, skipped only where no headless Chromium is installed
    let Some(mut p) = Page::launch("by_place_tab_groups_machines_quiet_first_and_fits_390_and_1440") else { return };
    let root = new_root("by-place");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    std::fs::create_dir_all(root.join("_global")).unwrap();
    std::fs::create_dir_all(root.join("seats")).unwrap();
    std::fs::write(
        root.join("_global/capacity.json"),
        json!({
            "at": now,
            "basis": "fab",
            "nodes": [
                {"host": "local", "executor": "local", "also": "hub-box", "state": "UP", "budget_cores": 32.0, "free": {"cores": 20.0}, "running": {"jobs": 1}, "probe": {"load": 4.0}, "online_cpus": 32.0},
                {"host": "quiet-box", "state": "UP", "budget_cores": 16.0, "free": {"cores": 16.0}, "running": {"jobs": 0}, "probe": {"load": 0.2}, "online_cpus": 16.0},
                {"host": "empty-builder", "state": "UP", "budget_cores": 64.0, "free": {"cores": 40.0}, "running": {"jobs": 3}, "probe": {"load": 12.0}, "online_cpus": 64.0}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let long_seat = "remote-agent-with-a-very-long-unbroken-name-for-mobile-wrap-0123456789";
    let seats = [
        json!({"seat": "hub-active", "face": "(o_o)", "state": "Working", "project": "fleet", "family": "claude", "updated": now}),
        json!({"seat": "quiet-one", "face": "(-_-)", "state": "Asleep", "project": "fleet", "family": "claude", "machine": "quiet-box", "updated": now - 7200.0}),
        json!({"seat": long_seat, "face": "(^_^)", "state": "On another computer", "project": "alpha", "family": "codex", "machine": "far-laptop", "last_turn_age": 30, "updated": now}),
    ];
    for rec in seats {
        std::fs::write(root.join(format!("seats/{}.json", rec["seat"].as_str().unwrap())), rec.to_string()).unwrap();
    }
    let s = estate_over(root);
    s.sign_in(&mut p);

    for (w, h) in [(390, 844), (1440, 900)] {
        p.size(w, h);
        p.open(&s.url("/seats?show=all"));
        assert!(p.within(STEP, "document.querySelectorAll('.ag-list>details').length === 3"), "{w}: Agents list shows 3 seats");
        p.open(&s.url("/seats?tab=places"));
        assert!(p.within(STEP, "document.querySelectorAll('.pl-house').length === 4"), "{w}: 4 houses rendered");
        assert!(
            p.is("document.documentElement.scrollWidth <= innerWidth"),
            "{w}: horizontal overflow: scrollWidth={} innerWidth={}",
            p.js("document.documentElement.scrollWidth"),
            p.js("innerWidth")
        );
        let order = p.js("[...document.querySelectorAll('.pl-house')].map(el => el.dataset.place)");
        let places: Vec<String> = serde_json::from_value(order).unwrap();
        let i_quiet = places.iter().position(|n| n == "quiet-box").expect("quiet-box present");
        let i_hub = places.iter().position(|n| n == "hub-box").expect("hub-box present");
        let i_empty = places.iter().position(|n| n == "empty-builder").expect("empty-builder present");
        assert!(i_quiet < i_hub && i_hub < i_empty, "{w}: quiet house precedes active hub precedes empty build box: {places:?}");
        assert!(
            p.is("document.querySelectorAll('.pl-a').length === 3 && document.querySelector('.pl').textContent.includes('3 build jobs running')"),
            "{w}: exact 3-seat parity + empty box jobs shown: {}",
            p.js("document.querySelector('.pl').textContent")
        );
        assert!(
            p.is("![...document.scripts].some(s => (s.src || '').includes('village') || (s.src || '').includes('three'))"),
            "{w}: Slice 1 loads no village JS"
        );
    }
}

#[test]
fn village_tab_renders_in_chromium_without_errors_at_390_and_1440() {
    // skip-vacuity-allow: real-browser check, skipped only where no headless Chromium is installed
    let Some(mut p) = Page::launch_with("village_tab_renders_in_chromium_without_errors_at_390_and_1440", &["--use-gl=angle", "--use-angle=swiftshader", "--enable-unsafe-swiftshader"]) else { return };
    let root = new_root("village-live");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    for dir in ["_global", "seats"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
    std::fs::write(root.join("_global/capacity.json"), json!({"at": now, "basis": "fab", "nodes": [
        {"host": "local", "executor": "local", "also": "hub-box", "state": "UP", "probe": {"load": 2.4}, "ram": {"free_gb": 64.0}},
        {"host": "quiet-box", "state": "UP", "probe": {"load": 0.2}, "ram": {"free_gb": 32.0}},
    ]}).to_string()).unwrap();
    for rec in [
        json!({"seat": "hub-active", "state": "Working", "project": "fleet", "family": "claude", "updated": now}),
        json!({"seat": "quiet-one", "state": "Asleep", "project": "fleet", "family": "codex", "machine": "quiet-box", "avatar": "owl", "tint": "9a6bd0", "updated": now - 7200.0}),
    ] { std::fs::write(root.join(format!("seats/{}.json", rec["seat"].as_str().unwrap())), rec.to_string()).unwrap(); }
    let s = estate_over(root.clone());
    s.sign_in(&mut p);
    p.size(390, 844);
    p.open(&s.url("/seats?tab=village"));
    assert!(p.is("!document.getElementById('village-canvas') && !performance.getEntriesByType('resource').some(r => r.name.includes('/village/') || r.name.includes('/api/world'))"), "off loads zero village bytes");
    std::fs::write(root.join("_global/settings.json"), r#"{"console.village":true}"#).unwrap();
    let pics = std::env::var_os("CONSOLE_PICTURES").map(PathBuf::from);
    if let Some(dir) = &pics { std::fs::create_dir_all(dir).unwrap(); }
    for (w, h) in [(390, 844), (1440, 900)] {
        p.size(w, h);
        p.open(&s.url("/seats?tab=village"));
        assert!(p.within(STEP, "window.__commons && window.__commons.houses && window.__commons.houses.size >= 2 && document.querySelector('#village-canvas canvas')"), "{w}: village mounted houses");
        let bad = p.js("performance.getEntriesByType('resource').filter(r => r.responseStatus >= 400).map(r => r.responseStatus + ' ' + r.name)");
        assert_eq!(bad, json!([]), "{w}: failed village requests: {bad}");
        assert!(p.is("document.getElementById('error-ribbon').classList.contains('hidden')"), "{w}: error ribbon visible: {}", p.js("document.getElementById('error-ribbon').textContent"));
        assert!(p.is("document.documentElement.scrollWidth <= innerWidth"), "{w}: horizontal overflow");
        if let Some(dir) = &pics { p.picture(&dir.join(format!("village-{w}x{h}.png"))); }
        let geo = p.js("(() => { const b = document.querySelector('header.bar').getBoundingClientRect(), st = document.getElementById('village-stage').getBoundingClientRect(), cv = document.querySelector('#village-canvas canvas').getBoundingClientRect(); return { ok: b.height > 20 && b.bottom <= st.top + 1 && st.height >= 380 && cv.width > 200 && cv.height >= 380 && cv.bottom <= st.bottom + 2, b: { t: b.top, b: b.bottom, h: b.height }, st: { t: st.top, b: st.bottom, w: st.width, h: st.height }, cv: { t: cv.top, b: cv.bottom, w: cv.width, h: cv.height } }; })()");
        assert_eq!(geo["ok"], json!(true), "{w}: stage/header geometry wrong: {geo}");
    }
}

/// Pictures for a person's eyes, over the fixture or a copied estate.
#[test]
fn pictures_of_the_pages_when_asked() {
    // skip-vacuity-allow: draws pictures for a person who names a folder; it judges nothing, so a run without one loses nothing
    let Some(out) = std::env::var_os("CONSOLE_PICTURES").map(PathBuf::from) else { return };
    let rule = format!("--host-resolver-rules=MAP {HUB} {HUB_AT}");
    let mut p = Page::launch_with("pictures_of_the_pages_when_asked", &[&rule]).expect("pictures need a browser");
    if let Some(tag) = std::env::var_os("CONSOLE_PICTURES_BUSY") {
        std::fs::create_dir_all(&out).unwrap();
        // The folder above the root is the home its caches stand in.
        let root = new_root("busy").join(".fleet");
        std::fs::create_dir_all(root.join("_global")).unwrap();
        busy::plant(&root);
        let s = estate_over(root);
        busy::talk(&s);
        s.sign_in(&mut p);
        let tag = tag.to_string_lossy();
        return busy::walk(&mut p, &s, &out, &[390, 960], if tag == "1" { "" } else { &tag });
    }
    let s = match std::env::var_os("CONSOLE_PICTURES_ESTATE") {
        Some(root) => Served::over(PathBuf::from(root), true),
        None => {
            let root = new_root("pictures");
            // CONSOLE_PICTURES_EMPTY draws On You with nothing waiting.
            if std::env::var_os("CONSOLE_PICTURES_EMPTY").is_none() { waiting(&root); }
            std::fs::create_dir_all(root.join("_global")).unwrap();
            std::fs::write(root.join("_global/lands.jsonl"), format!(
                "{}\n{}\n",
                json!({"ts": "2026-12-26T09:00:00Z", "sha": format!("{:040x}", 7), "project": "fleet", "lane": "lane/qwen2-console-third-look-14232", "author": "qwen-2", "subject": "fix(console): the times stand under the chart's ends"}),
                json!({"ts": "2026-12-26T09:31:00Z", "sha": format!("{:040x}", 8), "project": "fleet", "lane": "lane/far-member-wish-1226~2", "author": "qwen-2"})
            )).unwrap();
            estate_over(root)
        }
    };
    std::fs::create_dir_all(&out).unwrap();
    let pages = std::env::var("CONSOLE_PICTURES_PAGES").unwrap_or_else(|_| "/chat,/chat/alpha".into());
    // CONSOLE_PICTURES_WIDTHS picks the widths to draw (default: the full sweep below).
    let widths: Vec<u32> = std::env::var("CONSOLE_PICTURES_WIDTHS")
        .map(|v| v.split(',').map(|w| w.trim().parse().expect("CONSOLE_PICTURES_WIDTHS wants comma-separated numbers")).collect())
        .unwrap_or_else(|_| vec![2576, 1920, 1440, 1100, 760, 390]);
    if let Ok(zone) = std::env::var("CONSOLE_PICTURES_ZONE") { p.call("Emulation.setTimezoneOverride", json!({"timezoneId": zone})); }
    // CONSOLE_PICTURES_READERS picks the readers to draw (default: these three; phone-out and phone are his own device over
    // the tailnet, before and after its one press).
    let readers_env = std::env::var("CONSOLE_PICTURES_READERS").ok();
    let readers: Vec<&str> = readers_env.as_deref().map(|v| v.split(',').map(str::trim).collect())
        .unwrap_or_else(|| vec!["out", "window", "in"]);
    for reader in readers {
        let door = if reader.starts_with("phone") { Door::Device } else { Door::Owner };
        if reader == "phone-out" { assert!(s.tailnet_door(), "the tailnet door opens"); }
        if reader == "phone" {
            // After phone-out, whose door it uses.
            p.open(&s.at(door, "/on-you"));
            assert!(p.mouse("#owner-device-sign-in", true) && p.within(STEP, "document.readyState === 'complete' && document.querySelector('.me')"));
        }
        if reader == "in" { s.sign_in(&mut p); }
        if reader == "window" {
            p.size(1440, 900);
            s.approve_window(&mut p, "/on-you");
            assert!(p.within(STEP, "document.querySelector('#approved-window')"));
        }
        // Each reader has an address of its own, and a browser keeps a theme by address.
        if let Ok(theme) = std::env::var("CONSOLE_PICTURES_THEME") { p.open(&s.url(&format!("/chat?theme={theme}"))); }
        for path in pages.split(',') {
            for (w, scheme) in widths.iter().copied().flat_map(|w| [(w, "light"), (w, "dark")]) {
                p.size(w, if w > 2000 { 1300 } else if w < 768 { 844 } else { 900 });
                p.call("Emulation.setEmulatedMedia", json!({"features": [{"name": "prefers-color-scheme", "value": scheme}]}));
                p.open(&s.at(door, path));
                if reader == "window" { p.within(STEP, "document.querySelector('#approved-window')"); }
                p.js("new Promise(drawn => requestAnimationFrame(() => requestAnimationFrame(() => drawn(1))))");
                let name = format!("{}-{}-{w}-{scheme}.png", path.trim_matches('/').replace(['/', '?', '='], "-"), reader);
                p.picture(&out.join(&name));
                let seen = p.js("(async () => { try { return {bytes: (await (await fetch(location.href)).blob()).size, ms: Math.round(performance.getEntriesByType('navigation')[0].responseEnd - performance.getEntriesByType('navigation')[0].requestStart), side: document.documentElement.scrollWidth, articles: document.querySelectorAll('#rows article').length, in_sight: [...document.querySelectorAll('#rows article')].filter(a => { const r = a.getBoundingClientRect(); return r.height && r.bottom > 0 && r.top < innerHeight; }).length, exchanges: [...document.querySelectorAll('section.exchanges article')].map(a => a.className.replace('turn ', '') + ':' + a.textContent.replace(/\\s+/g, ' ').trim().slice(0, 90)), said: (await (await fetch(location.pathname + (location.search ? '&' : '?') + 'format=json')).json())?.data?.room?.said ?? null}; } catch (e) { return {error: String(e)}; } })()");
                println!("PICTURE {name} {seen}");
            }
        }
        // One answer to a task card, pressed as he presses it: it is sent, and the card no longer waits.
        if reader == "phone" && p.is("document.querySelector('.tell') && location.pathname === '/on-you'") {
            assert!(p.mouse(".tell summary", true) && p.mouse(".tell textarea", true));
            p.type_text("Renew it for two years.");
            both_ways(&mut p, "answering");
            assert!(p.mouse(".tell[open] button", true) && p.within(STEP, "document.querySelector('#said').textContent.startsWith('Sent to ')"), "{}", p.js("document.querySelector('main').textContent"));
            assert!(p.within(STEP, "[...document.querySelectorAll('.fold')].some(f => !f.open && f.textContent.includes('Renew it for two years.'))"), "the answered card stands folded");
            both_ways(&mut p, "answer-sent");
        }
    }
}
