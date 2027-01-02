//! A Call window opens the voice front's lane and nothing else, for one phone, and only while it stands.
use super::*;
use crate::{ChatPage, ConsoleDoorBackend, OwnerDoor, OwnerDoorSettings};
use fleetd_chat::store::{dm_room, ChatStore};
use serde_json::json;
use std::collections::BTreeSet;
use std::io::Cursor;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::mpsc;
use crate::testwait::until;

const HUB: Ipv4Addr = Ipv4Addr::LOCALHOST;
/// Another device of the network, on this machine's own device "lo".
const STRANGER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 9);

struct Mem(Cursor<Vec<u8>>, Vec<u8>);
impl Read for Mem {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.0.read(buf) }
}
impl Write for Mem {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> { self.1.write(buf) }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn tail_ip(last: u8) -> Ipv4Addr { Ipv4Addr::new(100, 64, 0, last) }

struct Line {
    root: PathBuf,
    console: Arc<Console>,
    cookie: String,
    /// Another device of his answers at the phone's address.
    swapped: Arc<AtomicBool>,
    /// Who calls: the last number of the address of his device, 0 for a stranger.
    caller: Arc<AtomicUsize>,
}

impl Drop for Line {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
}

impl Line {
    fn new(name: &str, model: &str, routes: BTreeSet<String>) -> Self { Self::with_calls(name, model, routes, vec!["true".into()], 5070) }

    fn with_calls(name: &str, model: &str, routes: BTreeSet<String>, program: Vec<String>, port: u16) -> Self {
        let root = std::env::temp_dir().join(format!("call-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, chat) = (root.join("_global"), root.join("chat"));
        for dir in [&global, &chat, &root.join("run")] { std::fs::create_dir_all(dir).unwrap(); }
        let mut lists = json!({"chat.owner_names": ["sam"], "console.owner_logins": ["sam@example.invalid"], "console.worker_devices": ["build/worker"]});
        lists.as_object_mut().unwrap().append(&mut crate::voice_front::asks_at(model));
        std::fs::write(global.join("settings.json"), lists.to_string()).unwrap();
        std::fs::write(chat.join(".roster.json"), json!({"keeper": {"session": null, "sessions": [], "aliases": []}}).to_string()).unwrap();
        let (swapped, caller) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let console = Self::open(&root, lists, routes, (program, port), &swapped, &caller);
        let store = ChatStore::new(&chat, &root).with_settings_root(&global);
        for (seat, text) in [("voice-front", "LANE-WORDS"), ("keeper", "PRIVATE-WORDS")] {
            fleetd_chat::post::dm(&store, seat, "sam", text, &Default::default()).unwrap();
        }
        let mut line = Self { root, console, cookie: String::new(), swapped, caller };
        line.cookie = line.sign_in(5);
        line
    }

    fn sign_in(&self, from: u8) -> String {
        let signed = self.send(from, "POST /api/owner/device", "X-Fleet-Device: sign-in\r\n", "");
        signed.split("Set-Cookie: ").nth(1).expect("the device signs in").split(';').next().unwrap().to_owned()
    }

    /// The console as a start makes it on what stands under `root`.
    fn open(root: &Path, lists: Value, routes: BTreeSet<String>, (program, port): (Vec<String>, u16), swapped: &Arc<AtomicBool>, caller: &Arc<AtomicUsize>) -> Arc<Console> {
        let (root, global, chat) = (root.to_path_buf(), root.join("_global"), root.join("chat"));
        let pages = root.join("pages");
        let decisions = Arc::new(DecisionStore::new(global.clone(), chat.clone(), root.clone()).with_agent_pages(Arc::new(move |_: &str| Ok(vec![pages.clone()]))));
        let backend = Arc::new(ConsoleDoorBackend::new(Arc::clone(&decisions)));
        let door = OwnerDoorSettings { state_root: root.clone(), port: 7434, console_port: 7433, ..Default::default() };
        let door = Arc::new(OwnerDoor::new_unpublished(door, backend.clone()).unwrap());
        let mut policy = lists.as_object().unwrap().clone();
        policy.insert("console.tailnet_bind".into(), json!(tail_ip(1).to_string()));
        policy.insert("console.tailnet_peers".into(), json!([tail_ip(1).to_string(), tail_ip(5).to_string(), tail_ip(6).to_string()]));
        let mut settings = ConsoleSettings { port: 7433, ..Default::default() };
        settings.apply_overrides(&policy);
        settings.write_routes = routes;
        (settings.call_program, settings.call_port) = (program, port);
        let (other, caller) = (Arc::clone(swapped), Arc::clone(caller));
        let console = Console::try_new(root.clone(), settings, Some("tok".into()), door, backend).unwrap()
            .with_chat(Arc::new(ChatPage::with_settings_root(&chat, &root, &global)))
            .with_decisions(decisions)
            .with_device_os(Arc::new(|peer| Some(if peer.ip() == IpAddr::V4(tail_ip(5)) { ("phone".into(), "iOS".into()) } else { ("laptop".into(), "linux".into()) })))
            .with_owner_device_lookup(Arc::new(move |peer| {
                let IpAddr::V4(ip) = peer.ip() else { return None };
                if ip == STRANGER { caller.store(0, Ordering::SeqCst) }
                let ip = if ip.is_loopback() { tail_ip(caller.load(Ordering::SeqCst) as u8) } else { ip };
                if ip == tail_ip(0) { return Some(unidentified("nobody")) }
                let id = if ip == tail_ip(5) && !other.load(Ordering::SeqCst) { "phone" } else { "laptop" };
                OwnerDevice::verified(&policy, &BTreeSet::from(["build".to_owned()]), ("sam@example.invalid".into(), id.into(), format!("sams-{id}.example.invalid")))
            }));
        // What a start binds, and no request: a listener that takes none.
        let console = Arc::new(console);
        drop(crate::start_console_http(TcpListener::bind("127.0.0.1:0").unwrap(), Arc::clone(&console), ListenerKind::Tailnet).unwrap());
        console
    }

    /// From the hub's own address (0), or from the device at that end of the network.
    fn send(&self, from: u8, verb: &str, headers: &str, body: &str) -> String {
        let (host, peer, listener) = if from == 0 { (HUB, HUB, ListenerKind::Loopback) } else { (tail_ip(1), tail_ip(from), ListenerKind::Tailnet) };
        let kind = if headers.contains("Content-Type") { "" } else { "Content-Type: application/json\r\n" };
        let raw = format!("{verb} HTTP/1.1\r\nHost: {host}:7433\r\nOrigin: http://{host}:7433\r\nSec-Fetch-Site: same-origin\r\n{kind}{headers}Content-Length: {}\r\n\r\n{body}", body.len());
        let mut s = Mem(Cursor::new(raw.into_bytes()), Vec::new());
        self.console.handle_peer(&mut s, (IpAddr::V4(peer), 42_000).into(), listener).unwrap();
        String::from_utf8_lossy(&s.1).into_owned()
    }

    fn press(&self, from: u8, cookie: &str, action: &str) -> String {
        self.send(from, &format!("POST /api/window/{action}"), &format!("X-Fleet-Page: tok\r\nCookie: {cookie}\r\n"), "{}")
    }

    /// The press on the phone, and a key as the line for calls makes one for a child.
    fn grant(&self) -> String {
        assert_eq!(status(&self.press(0, &self.cookie, "call-on")), "403", "never from the hub's own address");
        let answer = self.press(5, &self.cookie, "call-on");
        assert_eq!(status(&answer), "200", "{answer}");
        let time = window::now().unwrap();
        let id = self.console.windows.call(time).unwrap().expect("a window stands").id;
        self.console.windows.rekey_call(&id, time).unwrap()
    }

    /// The press on the phone, whose calls then come from this machine's own address: its device here is "lo".
    fn call_on(&self) -> String {
        let answer = self.press(5, &self.cookie, "call-on");
        assert_eq!(status(&answer), "200", "{answer}");
        let time = window::now().unwrap();
        let w = self.console.windows.call(time).unwrap().expect("a window stands");
        self.console.windows.grant_call(&w.binding, &w.device, (HUB, 42_000).into(), time, self.console.window_ttl()).unwrap();
        self.console.calls.ring();
        answer
    }

    /// The line on "lo", begun as fleetd begins it: by a thread that holds the control signals back.
    fn start(&self) -> CallLine {
        std::thread::scope(|s| s.spawn(|| {
            let _held = fleetd_infra::signals::ControlSignals::block_before_threads().unwrap();
            self.console.start_calls_on("lo", IpAddr::V4(HUB)).expect("the line runs")
        }).join().unwrap())
    }

    fn words(&self, key: &str, text: &str) -> String {
        self.send(0, "POST /api/owner/dm", &key_headers(key), &json!({"seat": "voice-front", "text": text}).to_string())
    }

    /// Every line of every room, private lanes too.
    fn rows(&self) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() { walk(&path, out) } else if path.extension().is_some_and(|x| x == "jsonl") {
                    out.extend(std::fs::read_to_string(path).unwrap().lines().filter(|l| l.contains("\"text\"")).map(str::to_owned));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root.join("chat"), &mut out);
        out
    }
}

fn key_headers(key: &str) -> String { format!("X-Fleet-Window: {key}\r\nX-Fleet-Page: tok\r\n") }

fn status(answer: &str) -> &str { answer.split(' ').nth(1).unwrap_or("") }

/// Every address under /api that this crate's own source names.
fn api_addresses() -> BTreeSet<String> {
    fn walk(dir: &Path, out: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() { walk(&path, out); continue }
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            for part in text.split("\"/api/").skip(1) {
                let end = part.find(|c: char| !(c.is_ascii_alphanumeric() || "/-_.".contains(c))).unwrap_or(part.len());
                out.insert(format!("/api/{}", &part[..end]));
            }
        }
    }
    let mut out = crate::registry::default_write_routes().clone();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    assert!(out.len() > 50, "the source was read: {}", out.len());
    out
}

/// danger: login: what stands in the address gets into the link that starts a call on his phone
#[test]
fn only_a_plain_address_becomes_a_link_and_android_calls_with_one_press() {
    let script = [r#"const all=[];const node=t=>{const n={tag:t,kids:[],addEventListener(){},append(...k){this.kids.push(...k)},replaceChildren(){this.kids=[]},setAttribute(){}};all.push(n);return n};
let address,agent;const document={createElement:node,body:{dataset:{}},addEventListener(){},querySelector:()=>({after(){}}),getElementById:()=>null};
Object.defineProperty(globalThis,"navigator",{value:{get userAgent(){return agent}}});
globalThis.fetch=async()=>({ok:true,json:async()=>({state:"on",address})});"#, &include_str!("../../assets/console_call.js").replace("export ", ""),
        r#"(async()=>{for(const a of["Linux; Android 15","X11"])for(const s of["sip:fleet@192.0.2.1:5070;transport=tcp","sip:fleet@1.2.3.4#Intent;package=other;end"]){
agent=a;address=s;all.length=0;await draw();console.log(all.filter(n=>n.tag==="a"&&!n.target).map(n=>n.href).join(" ")||"-")}})();"#].join("\n");
    let out = fleetd_infra::child::capped(&mut std::process::Command::new("node"), Some(script.as_bytes()), Duration::from_secs(60), 1 << 20).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.out).lines().collect::<Vec<_>>(), [
        "intent:fleet@192.0.2.1:5070;transport=tcp#Intent;scheme=sip;action=android.intent.action.CALL;end", "-",
        "sip:fleet@192.0.2.1:5070;transport=tcp", "-"], "{}", String::from_utf8_lossy(&out.err));
}

/// danger: login: the key of a call opens an address that is not the call's
#[test]
fn a_call_key_opens_the_voice_fronts_lane_and_nothing_else() {
    let all = api_addresses();
    let line = Line::new("walk", "http://127.0.0.1:9/v1", all.clone());
    let key = line.grant();
    let headers = key_headers(&key);
    let named = ["/api/owner/dm", "/api/owner/voice/call", "/api/owner/voice/eot", "/api/owner/voice/stt", "/api/owner/voice/tts", "/api/owner/voice/warm"];
    // His words last: they make a turn.
    for path in all.iter().filter(|p| **p != "/api/owner/dm") {
        let sound = path.ends_with("/stt") || path.ends_with("/eot");
        let (more, body) = if sound { ("Content-Type: audio/wav\r\n", "RIFF") } else { ("", "{}") };
        let answer = line.send(0, &format!("POST {path}"), &format!("{headers}{more}"), body);
        assert_eq!(status(&answer) != "403", named.contains(&path.as_str()), "POST {path}: {answer:.300}");
        let answer = line.send(0, &format!("GET {path}"), &headers, "");
        assert_eq!(status(&answer), "404", "GET {path}: {answer:.300}");
    }
    let before = line.rows().len();
    let other = line.send(0, "POST /api/owner/dm", &headers, &json!({"seat": "keeper", "text": "go"}).to_string());
    assert_eq!((status(&other), line.rows().len()), ("403", before), "an agent's own lane: {other:.300}");

    let (front, private) = (format!("/chat/{}", dm_room("voice-front")), format!("chat/{}", dm_room("keeper")));
    let pages = crate::registry::PAGES.iter().map(|p| p.key).chain(["", "node-history", "activity", "map", "chat/main", &private]);
    for page in pages {
        for query in ["", "?stream=1&max_events=1", "?format=json", "?q=WORDS", "?part=receipts", "?dms=1", "?last=500"] {
            let answer = line.send(0, &format!("GET /{page}{query}"), &headers, "");
            for hers in ["text/event-stream", "data-key=\"tok\"", "PRIVATE-WORDS", "LANE-WORDS"] {
                assert!(!answer.contains(hers), "GET /{page}{query} gives {hers}");
            }
        }
    }
    for query in ["?format=json", "?q=WORDS", "?last=500", "?full=1", "?stream=1&q=x"] {
        let answer = line.send(0, &format!("GET {front}{query}"), &headers, "");
        assert!(!answer.contains("LANE-WORDS") && !answer.contains("text/event-stream") && !answer.contains("data-key=\"tok\""), "{query}");
    }
    let lane = line.send(0, &format!("GET {front}"), &headers, "");
    assert!(lane.contains("LANE-WORDS") && lane.contains("data-key=\"tok\"") && lane.contains("data-voice"), "his own lane is drawn: {lane:.400}");
    assert!(!lane.contains("PRIVATE-WORDS") && !lane.contains(&private), "and no other");
    // Words to a lane taken away: the page is a read, and of this lane alone all the same.
    let mut fewer = crate::registry::default_write_routes().clone();
    fewer.remove("/api/owner/dm");
    let read = Line::new("read-only", "http://127.0.0.1:9/v1", fewer);
    let shown = read.send(0, &format!("GET {front}"), &key_headers(&read.grant()), "");
    for hers in ["PRIVATE-WORDS", "keeper"] {
        assert!(!shown.contains(hers), "with no words to a lane the call is drawn {hers}: {}", shown.split("<main").nth(1).unwrap_or(&shown));
    }
    // The first call of all: nobody has said a word in that lane yet, so its page is the one of a room that is not there.
    let log = ChatStore::new(line.root.join("chat"), &line.root).room_path(&dm_room("voice-front"));
    std::fs::rename(&log, log.with_extension("off")).unwrap();
    let first = line.send(0, &format!("GET {front}"), &headers, "");
    for hers in ["PRIVATE-WORDS", "keeper", "data-tab"] {
        assert!(!first.contains(hers), "the first call is drawn {hers}: {}", first.split("<main").nth(1).unwrap_or(&first));
    }
    std::fs::rename(log.with_extension("off"), &log).unwrap();
    let stream = line.send(0, &format!("GET {front}?stream=1&max_events=1"), &headers, "");
    assert!(stream.contains("text/event-stream") && stream.contains("event: hello"), "{stream:.300}");
    assert_eq!(status(&line.words(&key, "Hello there.")), "200");

    line.console.chat.as_ref().unwrap().voice_settled();
    // Its lane leads to an agent's since a rename, or nobody can tell whether it does.
    let redirect = line.root.join("chat").join(format!(".dm-redirect.{}", dm_room("voice-front")));
    for reads in [true, false] {
        if reads { std::fs::write(&redirect, dm_room("keeper")).unwrap(); } else { std::fs::create_dir(&redirect).unwrap(); }
        let before = line.rows().len();
        assert_eq!((status(&line.words(&key, "Hello keeper.")), line.rows().len()), ("403", before), "a redirect that reads: {reads}");
        assert!(!line.send(0, &format!("GET {front}"), &headers, "").contains("LANE-WORDS"));
        if reads { std::fs::remove_file(&redirect).unwrap(); } else { std::fs::remove_dir(&redirect).unwrap(); }
    }

    // An agent takes the voice front's name: its lane is private now.
    std::fs::write(line.root.join("chat/.roster.json"), json!({"voice-front": {"session": null, "sessions": [], "aliases": []}}).to_string()).unwrap();
    line.console.chat.as_ref().unwrap().voice_settled();
    let before = line.rows().len();
    assert_eq!((status(&line.words(&key, "Hello again.")), line.rows().len()), ("403", before));
    assert!(!line.send(0, &format!("GET {front}"), &headers, "").contains("LANE-WORDS"));
}

/// danger: login: words of a call go out after he ended it
#[test]
fn a_call_ended_while_a_sentence_is_on_its_way_posts_nothing() {
    for ended in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let ((asked, is_asked), (go, goes)) = (mpsc::channel(), mpsc::channel::<()>());
        let model = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.read(&mut [0u8; 65_536]);
            asked.send(()).unwrap();
            goes.recv().unwrap();
            let said = json!({"choices": [{"message": {"content": "All is well."}}]}).to_string();
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{said}", said.len());
        });
        let line = Line::new(if ended { "ended" } else { "goes-on" }, &url, crate::registry::default_write_routes().clone());
        let key = line.grant();
        assert_eq!(status(&line.words(&key, "How is it going?")), "200");
        is_asked.recv_timeout(Duration::from_secs(20)).expect("the model is asked");
        let before = line.rows();
        assert!(before.iter().any(|r| r.contains("How is it going?") && r.contains("\"origin\":\"phone\"")), "{before:?}");
        if ended {
            let out = line.send(5, "POST /api/owner/signout", &format!("X-Fleet-Page: tok\r\nCookie: {}\r\n", line.cookie), "{}");
            assert_eq!(status(&out), "200", "{out:.300}");
        }
        go.send(()).unwrap();
        model.join().unwrap();
        line.console.chat.as_ref().unwrap().voice_settled();
        assert_eq!(line.rows().len() > before.len(), !ended, "ended {ended}: {:?}", line.rows());
        if ended {
            assert_eq!(status(&line.words(&key, "And now?")), "403");
            assert_eq!(line.rows().len(), before.len());
        }
    }
}

/// danger: secret: somebody who is not signed in gets the app's file or another file of the hub
#[test]
fn the_calling_apps_files_go_to_a_signed_in_device_of_his_alone() {
    let line = Line::new("own-app", "http://127.0.0.1:9/v1", crate::registry::default_write_routes().clone());
    let dir = line.root.join("_global/fleet-call");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [("FleetCall.apk", "THE-APP"), ("LICENSE.txt", "THE-LICENCE"), ("version.txt", "96.1.7-fleet1\n")] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    let ask = |line: &Line, from: u8, verb: &str, cookie: &str| line.send(from, verb, &format!("Cookie: {cookie}\r\n"), "");
    let own = line.cookie.clone();
    for (file, words) in [("FleetCall.apk", "THE-APP"), ("LICENSE.txt", "THE-LICENCE")] {
        let get = format!("GET /fleet-call/{file}");
        let answer = ask(&line, 5, &get, &own);
        assert!(status(&answer) == "200" && answer.ends_with(&format!("\r\n\r\n{words}")) && answer.contains(&format!("Content-Length: {}\r\n", words.len())), "{answer}");
        let head = ask(&line, 5, &format!("HEAD /fleet-call/{file}"), &own);
        assert!(status(&head) == "200" && !head.contains(words), "{head}");
        // The hub's own address, a device without the sign-in, and another device with this one's cookie.
        for (from, cookie) in [(0, own.as_str()), (5, "fleet_owner=no"), (6, own.as_str())] {
            let refused = ask(&line, from, &get, cookie);
            assert_eq!((status(&refused), refused.contains(words)), ("404", false), "{from} {refused}");
            assert_eq!(refused, ask(&line, from, "GET /no-such-page", cookie), "as for a page that is not there");
        }
    }
    assert!(line.press(5, &own, "call").contains("\"own\":\"96.1.7-fleet1\""));
    for other in ["version.txt", "../settings.json", "%2e%2e/settings.json", "FleetCall.apk/../../settings.json"] {
        let answer = ask(&line, 5, &format!("GET /fleet-call/{other}"), &own);
        assert!(status(&answer) != "200" && !answer.contains("owner_logins"), "{other}: {answer}");
    }
    // A link in the folder is not followed, and without the three files nothing is offered.
    std::fs::remove_file(dir.join("FleetCall.apk")).unwrap();
    std::os::unix::fs::symlink(line.root.join("_global/settings.json"), dir.join("FleetCall.apk")).unwrap();
    for file in ["FleetCall.apk", "LICENSE.txt"] {
        let answer = ask(&line, 5, &format!("GET /fleet-call/{file}"), &own);
        assert_eq!((status(&answer), answer.contains("owner_logins")), ("404", false), "{answer}");
    }
    assert!(line.press(5, &own, "call").contains("\"own\":null"));
}

/// danger: login: another device of his speaks with the phone's key
#[test]
fn a_call_key_is_the_one_phones() {
    let mut line = Line::new("other-device", "http://127.0.0.1:9/v1", crate::registry::default_write_routes().clone());
    let key = line.grant();
    let before = line.rows().len();
    let cookie = line.sign_in(6);
    let hello = json!({"seat": "voice-front", "text": "Hello."}).to_string();
    let answer = line.send(6, "POST /api/owner/dm", &format!("{}Cookie: {cookie}\r\n", key_headers(&key)), &hello);
    assert_eq!((status(&answer), line.rows().len()), ("403", before), "{answer:.300}");
    // The laptop answers at the address the phone pressed from.
    line.swapped.store(true, Ordering::SeqCst);
    assert_eq!((status(&line.words(&key, "Hello.")), line.rows().len()), ("403", before));
    line.swapped.store(false, Ordering::SeqCst);
    assert_eq!(status(&line.words(&key, "Hello.")), "403", "and that ended it");
    let (first, second) = (line.grant(), line.grant());
    assert_eq!((status(&line.words(&first, "Hello.")), status(&line.words(&second, "Hello."))), ("403", "200"), "a new one takes the place of the old");
    // fleetd died in a call and starts with no program for calls: what stands in the record opens nothing.
    let lane = format!("GET /chat/{}", dm_room("voice-front"));
    assert!(line.send(0, &lane, &key_headers(&second), "").contains("LANE-WORDS"));
    let lists = serde_json::from_str(&std::fs::read_to_string(line.root.join("_global/settings.json")).unwrap()).unwrap();
    let routes = line.console.settings.write_routes.clone();
    line.console = Line::open(&line.root, lists, routes, (Vec::new(), 5070), &line.swapped, &line.caller);
    let before = line.rows().len();
    assert_eq!((status(&line.words(&second, "Hello.")), line.rows().len()), ("403", before), "no calls, no key");
    let left = line.console.windows.call(window::now().unwrap()).unwrap().expect("the record holds it still").id;
    assert!(!line.console.call_gate(&left).expect("its devices are looked up").open(), "what that call left behind is told to nobody");
    assert!(!line.send(0, &lane, &key_headers(&second), "").contains("LANE-WORDS"));
    assert_eq!(status(&line.send(0, "POST /api/window/call", &key_headers(&second), "{}")), "403");
    let told = line.press(5, &line.cookie, "call");
    assert!(told.contains("\"state\":\"none\""), "{told}");
}

/// danger: login: a door for calls that nobody opened; refusal: calls that cannot work and do not say why
#[test]
fn nothing_listens_unasked_and_what_calls_lack_is_said() {
    assert!(ConsoleSettings::default().call_program.is_empty(), "no program of one's own as shipped");
    let line = Line::with_calls("lacks", "http://127.0.0.1:9/v1", crate::registry::default_write_routes().clone(), Vec::new(), 0);
    assert!(line.console.start_calls_on("lo", IpAddr::V4(HUB)).is_none(), "nothing listens");
    let release = line.root.join("release");
    let program = release.join("contrib/phone-call");
    let find = |private| line.console.calls.find(private, Some(&release));
    let said = || line.console.calls.missing().unwrap_or_default();
    assert!(find(true).is_none() && said().contains("does not carry"), "{}", said());
    std::fs::create_dir_all(&program).unwrap();
    std::fs::write(program.join("call.py"), "print('Calls need the library libopus.so.0 on this computer.')\n").unwrap();
    assert!(find(false).is_none() && said().contains("private network"), "{}", said());
    assert!(find(true).is_none() && said() == "Calls need the library libopus.so.0 on this computer.", "{}", said());
    let told = line.press(5, &line.cookie, "call");
    assert!(told.contains("\"state\":\"none\"") && told.contains("\"missing\":\"Calls need the library libopus.so.0"), "{told}");
    std::fs::write(program.join("call.py"), "").unwrap();
    let words = find(true).expect("all is there");
    // The release's own program hears and speaks through servers of one's own: the page names the first one missing.
    let told = line.press(5, &line.cookie, "call");
    assert!(told.contains("\"state\":\"none\"") && told.contains("console.voice_stt"), "{told}");
    assert_eq!((words.len(), line.console.calls.missing()), (3, None));
    assert!(words[2].ends_with("contrib/phone-call/call.py"), "{words:?}");

    // The app a page offers is the one the document names.
    let doc = include_str!("../../../../../docs/install.md");
    let app: Value = serde_json::from_str::<Value>(told.split("\r\n\r\n").nth(1).unwrap()).unwrap()["app"].take();
    for field in ["version", "play", "fdroid", "github"] {
        assert!(doc.contains(app[field].as_str().unwrap()), "{field}: {app}");
    }
}

/// danger: refusal: the first call of a fresh install ends at once, as its page finds no lane to draw
#[test]
fn a_call_draws_the_voice_fronts_lane_before_anybody_has_written_in_it() {
    let (line, _) = with_line("first-call");
    let key = line.grant();
    std::fs::remove_file(ChatStore::new(line.root.join("chat"), &line.root).room_path(&dm_room("voice-front"))).unwrap();
    let drawn = line.send(0, &format!("GET /chat/{}", dm_room("voice-front")), &key_headers(&key), "");
    assert!(status(&drawn) == "200" && drawn.contains(r#"data-write="dm""#), "{drawn:.600}");
}

/// The stand-in for the program that speaks a call: it keeps what it was given, answers on file 3, and hangs up when told.
/// The signals held back from it come first: a shell lets them all through once it has waited for a command.
const CHILD: &str = r#"h=$(grep SigBlk /proc/self/status); d=$1/$$; mkdir "$d"; echo "$h" >"$d/held"; cat <&4 >"$d/note"; cat /proc/$$/environ >"$d/environ"; cat /proc/$$/cmdline >"$d/cmdline"
ls /proc/$$/fd >"$d/files"; echo "a fault of kind X" >&2; sleep 300 & echo $! >"$d/helper"; trap 'echo bye >&3; exit 0' TERM; echo ready >&3; while :; do sleep 0.05; done"#;

/// A console whose line for calls listens on this machine's own device, and the folder its children leave their papers in.
fn with_line(name: &str) -> (Line, PathBuf) {
    let papers = std::env::temp_dir().join(format!("call-papers-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&papers);
    std::fs::create_dir_all(&papers).unwrap();
    let program = ["/bin/sh", "-c", CHILD, "child", papers.to_str().unwrap()].map(str::to_owned).to_vec();
    (Line::with_calls(name, "http://127.0.0.1:9/v1", crate::registry::default_write_routes().clone(), program, 0), papers)
}

fn dial(line: &Line) -> TcpStream {
    let port = until("the line is open", || line.console.calls.told().open);
    let s = TcpStream::connect((HUB, port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

fn hear(s: &mut TcpStream, words: &str) {
    let mut got = vec![0; words.len()];
    s.read_exact(&mut got).unwrap();
    assert_eq!(String::from_utf8_lossy(&got), words);
}

/// All that comes until the line is closed; a reset closes it too, a wait that runs out is a failure.
fn rest(s: &mut TcpStream) -> String {
    let mut out = Vec::new();
    match s.read_to_end(&mut out) {
        Err(e) if e.kind() != io::ErrorKind::ConnectionReset => panic!("the line stays open: {e}"),
        _ => String::from_utf8(out).unwrap(),
    }
}

fn children(papers: &Path) -> Vec<PathBuf> { std::fs::read_dir(papers).unwrap().map(|e| e.unwrap().path()).collect() }

fn note(child: &Path) -> Value {
    let raw = std::fs::read_to_string(child.join("note")).unwrap();
    assert_eq!(raw.matches('\n').count(), 1, "one line and its end");
    serde_json::from_str(&raw).unwrap()
}

fn gone(what: &str, pid: &str) {
    until(what, || std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())).map_or(true, |stat| stat.contains(") Z ")));
}

/// danger: login: another device, or a stranger, gets the voice's ear by calling
#[test]
fn only_the_one_phone_gets_a_byte_or_a_child() {
    let (line, papers) = with_line("who");
    let _open = line.start();
    let laptop = line.sign_in(6);
    assert_eq!(status(&line.press(6, &laptop, "call-on")), "403", "a laptop is no phone");
    assert_eq!(status(&line.press(5, "fleet_owner=no", "call-on")), "403", "nobody is signed in");
    assert_eq!(line.console.calls.told().open, None, "before the press nothing listens");
    let answer = line.call_on();
    assert!(answer.contains(&format!("sip:fleet@{}:0;transport=tcp", tail_ip(1))), "{answer}");
    let elsewhere = line.press(6, &laptop, "call");
    assert!(elsewhere.contains("\"state\":\"other\"") && !elsewhere.contains("sip:"), "{elsewhere}");
    for (n, who) in [0, 6].into_iter().enumerate() {
        line.caller.store(who, Ordering::SeqCst);
        let mut s = dial(&line);
        let _ = s.write_all(b"INVITE sip:fleet SIP/2.0\r\n\r\n");
        assert_eq!(rest(&mut s), "", "device {who}");
        assert_eq!((line.console.calls.told().refused, children(&papers).len()), (n as u64 + 1, 0), "device {who}");
    }
    // Another device rings without end: it is turned away unasked, and the phone comes through at once.
    line.caller.store(5, Ordering::SeqCst);
    let to = std::net::SocketAddrV4::new(HUB, line.console.calls.told().open.unwrap());
    let quiet = Arc::new(AtomicBool::new(false));
    for _ in 0..8 {
        let quiet = Arc::clone(&quiet);
        std::thread::spawn(move || for _ in 0..20_000 {
            if quiet.load(Ordering::SeqCst) { break }
            let _ = fleetd_infra::test_dial::dial_from(STRANGER, to);
        });
    }
    until("the stranger is turned away", || line.console.calls.told().refused > 500);
    assert_eq!(line.caller.load(Ordering::SeqCst), 5, "nobody is asked who the stranger is");
    hear(&mut dial(&line), "ready\n");
    quiet.store(true, Ordering::SeqCst);
    assert_eq!(children(&papers).len(), 1);
    let _ = std::fs::remove_dir_all(papers);
}

/// danger: login: a call goes on after "Off"
#[test]
fn off_ends_the_child_and_the_line_at_once_and_a_second_call_takes_the_place_of_the_first() {
    let (line, papers) = with_line("off");
    let open = line.start();
    line.caller.store(5, Ordering::SeqCst);
    line.call_on();
    let mut first = dial(&line);
    hear(&mut first, "ready\n");
    let one = children(&papers).remove(0);
    let old = note(&one)["key"].as_str().unwrap().to_owned();
    assert_eq!(status(&line.words(&old, "Hello.")), "200", "the key of a call speaks for him");
    let mut second = dial(&line);
    hear(&mut second, "ready\n");
    assert_eq!(rest(&mut first), "bye\n");
    let two = children(&papers).into_iter().find(|c| *c != one).unwrap();
    let key = note(&two)["key"].as_str().unwrap().to_owned();
    assert_eq!((status(&line.words(&old, "Hello.")), status(&line.words(&key, "Hello again."))), ("403", "200"));

    // The line at the top of a page: on his signed-in device alone, and only while a call is up.
    let page = |cookie: &str| line.send(5, "GET /", &format!("Cookie: {cookie}\r\n"), "");
    assert!(page(&line.cookie).contains("<p class=\"oncall\""), "{:.300}", page(&line.cookie));
    assert!(!page("fleet_owner=no").contains("oncall"));

    // "End call" hangs up and leaves the window standing; with no call up it changes nothing.
    assert_eq!(status(&line.press(5, "fleet_owner=no", "call-end")), "403", "nobody is signed in");
    assert_eq!(status(&line.words(&key, "Still there?")), "200", "and the call goes on");
    let ended = line.press(5, &line.cookie, "call-end");
    assert!(ended.contains("\"state\":\"on\""), "{ended}");
    assert_eq!(rest(&mut second), "bye\n");
    until("no call is up", || line.console.calls.told().up_since.is_none());
    assert_eq!(status(&line.words(&key, "Gone?")), "403");
    let idle = line.press(5, &line.cookie, "call-end");
    assert!(idle.contains("\"state\":\"on\"") && idle.contains("\"up_since\":null"), "{idle}");
    assert!(!page(&line.cookie).contains("oncall"), "no call, no line");
    let mut third = dial(&line);
    hear(&mut third, "ready\n");
    let three = children(&papers).into_iter().find(|c| *c != one && *c != two).unwrap();
    let key = note(&three)["key"].as_str().unwrap().to_owned();

    let answer = line.press(5, &line.cookie, "call-off");
    assert!(answer.contains("\"state\":\"off\""), "{answer}");
    assert_eq!(status(&line.words(&key, "And now?")), "403");
    assert_eq!(rest(&mut third), "bye\n");
    for child in [&one, &two, &three] {
        gone("the child ends", child.file_name().unwrap().to_str().unwrap());
        gone("what the child started ends", &std::fs::read_to_string(child.join("helper")).unwrap());
    }
    until("nothing listens", || line.console.calls.told().open.is_none());
    drop(open);
    let _ = std::fs::remove_dir_all(papers);
}

/// danger: reached-people: he calls one agent from its chat and his words go to the voice, or the next call still goes to that agent
#[test]
fn a_call_from_an_agents_chat_is_with_that_agent_once() {
    let (line, papers) = with_line("with-agent");
    let settings = line.root.join("_global/settings.json");
    let mut lists: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    lists["console.voice_front_room"] = json!("alpha");
    std::fs::write(&settings, lists.to_string()).unwrap();
    std::fs::write(line.root.join("chat/alpha.jsonl"), "").unwrap();
    let _open = line.start();
    let asks = |from: u8, cookie: &str, seat: &str| {
        let answer = line.send(from, "POST /api/window/call-for", &format!("X-Fleet-Page: tok\r\nCookie: {cookie}\r\n"), &json!({"seat": seat}).to_string());
        status(&answer).to_owned()
    };
    assert_eq!(asks(5, &line.cookie, "keeper"), "403", "no call is set up");
    line.caller.store(5, Ordering::SeqCst);
    line.call_on();
    assert_eq!((asks(5, "fleet_owner=no", "keeper"), asks(6, &line.sign_in(6), "keeper")), ("403".into(), "403".into()), "nobody, and another device");
    assert_eq!((asks(5, &line.cookie, "voice-front"), asks(5, &line.cookie, "nobody-here")), ("403".into(), "403".into()));
    let calls = || {
        let before = children(&papers);
        let mut s = dial(&line);
        hear(&mut s, "ready\n");
        let child = children(&papers).into_iter().find(|c| !before.contains(c)).unwrap();
        let key = note(&child)["key"].as_str().unwrap().to_owned();
        assert_eq!(status(&line.send(0, "POST /api/owner/voice/call", &key_headers(&key), r#"{"event":"open","seat":"voice-front"}"#)), "200");
        (s, key)
    };
    let has = |what: &str| line.rows().iter().filter(|row| row.contains(what)).count();
    assert_eq!(asks(5, &line.cookie, "keeper"), "200");
    let (first, key) = calls();
    until("he hears whom the call is with", || (has("Keeper is on the line.") == 1).then_some(()));
    assert_eq!(status(&line.words(&key, "Is the gate painted?")), "200");
    until("his words reach the agent", || (has("@keeper [ACT] [voice] Is the gate painted?") == 1).then_some(()));
    let (second, key) = calls();
    let hers = has(r#""from":"voice-front""#) + has(r#""from": "voice-front""#);
    assert_eq!(status(&line.words(&key, "Is the fence painted?")), "200");
    until("the voice answers", || (has(r#""from":"voice-front""#) + has(r#""from": "voice-front""#) > hers).then_some(()));
    assert_eq!((has("@keeper [ACT] [voice] Is the fence"), has("is on the line.")), (0, 1), "the next call is with the voice");
    assert_eq!(asks(5, &line.cookie, "keeper"), "403", "a press that comes after its call is not kept for the next one");
    line.press(5, &line.cookie, "call-end");
    until("no call is up", || line.console.calls.told().up_since.is_none());
    // Call on the Voice page takes back what was pressed in the agent's chat.
    assert_eq!((asks(5, &line.cookie, "keeper"), asks(5, &line.cookie, "")), ("200".into(), "200".into()));
    let third = calls();
    assert_eq!(has("is on the line."), 1);
    // He hangs up on an agent before a word of his went out: it is told so once, with the half sentence there was.
    line.press(5, &line.cookie, "call-end");
    until("no call is up", || line.console.calls.told().up_since.is_none());
    for (half, told) in [("", "; nothing was said that I could pass on."), ("Tell the lead to", "in the middle of a sentence: \\\"Tell the lead to\\\"")] {
        assert_eq!(asks(5, &line.cookie, "keeper"), "200");
        let (call, key) = calls();
        assert!(half.is_empty() || status(&line.words(&key, half)) == "200");
        let waits = || line.send(0, "POST /api/owner/voice/call", &key_headers(&key), r#"{"event":"quiet","seat":"voice-front"}"#);
        until("half a sentence waits", || (half.is_empty() || waits().contains("\"turns\":1")).then_some(()));
        assert_eq!(status(&line.send(0, "POST /api/owner/voice/call", &key_headers(&key), r#"{"event":"close","seat":"voice-front"}"#)), "200");
        line.press(5, &line.cookie, "call-end");
        until("the agent hears that he rang", || (has(told) == 1).then_some(()));
        until("no call is up", || line.console.calls.told().up_since.is_none());
        drop(call);
    }
    assert_eq!(has("He rang you at"), 2, "a call in which his words went out tells of none");
    drop((first, second, third));
    let _ = std::fs::remove_dir_all(papers);
}

/// danger: login: the key of a call lies where another program reads it
#[test]
fn the_key_stands_in_file_4_alone_and_a_restart_makes_a_new_one() {
    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() { files(&entry.path(), out) } else { out.push(entry.path()) }
        }
    }
    let (mut line, papers) = with_line("key");
    let open = line.start();
    line.caller.store(5, Ordering::SeqCst);
    let pressed = line.call_on();
    let log = line.root.join("run/calls.log");
    std::fs::write(&log, vec![b'.'; 256 * 1024 + 1]).unwrap();
    let mut s = dial(&line);
    hear(&mut s, "ready\n");
    let child = children(&papers).remove(0);
    let said = note(&child);
    let key = said["key"].as_str().unwrap().to_owned();
    assert_eq!((said["v"].as_u64(), said["base"].as_str(), said["page_token"].as_str(), said["front"].as_str(), said["most_s"].as_u64()), (Some(1), Some("http://127.0.0.1:7433"), Some("tok"), Some("voice-front"), Some(7200)));
    assert_eq!((said["lane"].as_str(), said["media_ip"].as_str(), said["peer"].as_str()), (Some(format!("/chat/{}", dm_room("voice-front")).as_str()), Some("127.0.0.1"), Some(s.local_addr().unwrap().to_string().as_str())));

    let read = |name: &str| std::fs::read_to_string(child.join(name)).unwrap();
    let mut names: Vec<String> = read("environ").split('\0').filter(|v| !v.is_empty()).map(|v| v.split('=').next().unwrap().to_owned()).collect();
    names.sort();
    assert_eq!(names, ["HOME", "LANG", "PATH"]);
    // 10 is the stand-in shell's own copy while it writes this list.
    assert_eq!(read("held"), "SigBlk:\t0000000000000000\n", "it can be told to hang up");
    assert_eq!(read("files").split_whitespace().filter(|n| *n != "10").collect::<Vec<_>>(), ["0", "1", "2", "3", "4"]);
    // What the child says on standard error is kept, private, beside one old log; the key does not stand in it.
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(logged.contains("console: a call begins\na fault of kind X\n") && !logged.contains(&key) && logged.len() < 200, "{logged}");
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&log).unwrap().permissions()) & 0o777, 0o600);
    assert!(log.with_extension("log.1").exists());
    assert_eq!(status(&line.words(&key, "Hello.")), "200");
    let state = line.press(5, &line.cookie, "call");
    let lane = line.send(0, &format!("GET /chat/{}", dm_room("voice-front")), &key_headers(&key), "");
    for (what, text) in [("its arguments", read("cmdline")), ("its environment", read("environ")), ("the press", pressed), ("the state", state), ("the lane", lane)] {
        assert!(!text.contains(&key), "the key is in {what}");
    }
    let mut kept = Vec::new();
    files(&line.root, &mut kept);
    assert!(kept.len() > 5, "{kept:?}");
    for file in kept {
        assert!(!String::from_utf8_lossy(&std::fs::read(&file).unwrap()).contains(&key), "the key is in {}", file.display());
    }

    // The console starts anew: the call is cut, the line is still on.
    let ends = line.console.windows.call(window::now().unwrap()).unwrap().unwrap().until;
    drop(open);
    assert_eq!(rest(&mut s), "bye\n");
    assert_eq!(status(&line.words(&key, "Hello.")), "403", "between calls no key counts");
    let lists = serde_json::from_str(&std::fs::read_to_string(line.root.join("_global/settings.json")).unwrap()).unwrap();
    let (program, routes) = (line.console.settings.call_program.clone(), line.console.settings.write_routes.clone());
    line.console = Line::open(&line.root, lists, routes, (program, 0), &line.swapped, &line.caller);
    let _open = line.start();
    hear(&mut dial(&line), "ready\n");
    let anew = children(&papers).into_iter().find(|c| *c != child).unwrap();
    let new = note(&anew)["key"].as_str().unwrap().to_owned();
    assert_eq!((status(&line.words(&key, "Hello.")), status(&line.words(&new, "Hello."))), ("403", "200"));
    assert_eq!(line.console.windows.call(window::now().unwrap()).unwrap().unwrap().until, ends, "a new key gives no more time");
    let _ = std::fs::remove_dir_all(papers);
}

#[path = "agent_page_tests.rs"]
mod agent_page;
