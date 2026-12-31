use super::*;

const LOOK: &str = "POST /api/owner/agent/page";
const PRESS: &str = "POST /api/owner/agent/page/press";
const WORD: &str = "zzsecretword";
const PICTURE: &str = "UElDVFVSRS1PRi1USEUtUEFHRQ";

/// A session's stream: says its address and one picture, and tells what was sent to it. Returns how often it was joined.
fn browser(root: &Path) -> (Arc<AtomicUsize>, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::create_dir_all(root.join("pages")).unwrap();
    std::fs::write(root.join("pages/default.stream"), listener.local_addr().unwrap().port().to_string()).unwrap();
    let (joined, (told, heard)) = (Arc::new(AtomicUsize::new(0)), mpsc::channel());
    let count = Arc::clone(&joined);
    std::thread::spawn(move || for stream in listener.incoming() {
        let (mut stream, told) = (stream.unwrap(), told.clone());
        count.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let mut head = Vec::new();
            let mut byte = [0];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 { head.push(byte[0]); }
            let _ = stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n");
            for text in [json!({"type": "tabs", "tabs": [{"tabId": "t1", "active": true, "url": "https://shop.example/login?token=HIDDEN"}]}),
                json!({"type": "frame", "seq": 1, "data": PICTURE, "metadata": {"deviceWidth": 800, "deviceHeight": 600}})] {
                let text = text.to_string();
                let mut frame = vec![0x81, 126];
                frame.extend_from_slice(&(text.len() as u16).to_be_bytes());
                frame.extend_from_slice(text.as_bytes());
                let _ = stream.write_all(&frame);
            }
            loop {
                let mut two = [0; 2];
                if stream.read_exact(&mut two).is_err() { return; }
                let mut length = (two[1] & 0x7f) as usize;
                if length == 126 { let mut more = [0; 2]; if stream.read_exact(&mut more).is_err() { return; } length = u16::from_be_bytes(more) as usize; }
                let mut mask = [0; 4];
                let mut text = vec![0; length];
                if stream.read_exact(&mut mask).and_then(|()| stream.read_exact(&mut text)).is_err() { return; }
                for (i, b) in text.iter_mut().enumerate() { *b ^= mask[i % 4]; }
                let _ = told.send(String::from_utf8_lossy(&text).into_owned());
            }
        });
    });
    (joined, heard)
}

/// A browser of the person that does `once` when the picture reaches it, and reads on.
struct Looking<'a> { request: Cursor<Vec<u8>>, got: Vec<u8>, once: Option<Box<dyn FnOnce() + 'a>> }
impl Read for Looking<'_> { fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.request.read(buf) } }
impl Write for Looking<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.got.extend_from_slice(buf);
        if String::from_utf8_lossy(&self.got).contains("event: frame") { if let Some(once) = self.once.take() { once(); } }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn owner(cookie: &str) -> String { format!("X-Fleet-Page: tok\r\nCookie: {cookie}\r\n") }

fn press(line: &Line, more: Value) -> String {
    let mut body = json!({"seat": "keeper", "session": "default", "tab": "\"t1\"", "url": "https://shop.example/login?token=HIDDEN"});
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    line.send(5, PRESS, &owner(&line.cookie), &body.to_string())
}

fn files(dir: &Path, found: &mut String) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() { files(&entry.path(), found); } else { found.push_str(&String::from_utf8_lossy(&std::fs::read(entry.path()).unwrap_or_default())); }
    }
}

#[test]
// danger: login: a page shows what its agent is signed in to, and takes a password
fn nobody_but_the_signed_in_owner_sees_or_presses_an_agents_web_page() {
    let mut line = Line::new("web-right", "http://127.0.0.1:9", crate::registry::default_write_routes().clone());
    let (joined, heard) = browser(&line.root);
    let cookie = line.cookie.clone();
    let asked = json!({"seat": "keeper", "kind": "text", "text": "x", "session": "default"}).to_string();
    let refused = |line: &Line, from: u8, headers: &str, who: &str| for verb in [LOOK, PRESS] {
        let answer = line.send(from, verb, headers, &asked);
        assert_ne!(status(&answer), "200", "{who} {verb}: {answer}");
        assert!(!answer.contains("event:") && !answer.contains("shop.example"), "{who} {verb}: {answer}");
    };
    refused(&line, 5, "X-Fleet-Page: tok\r\n", "no sign-in");
    refused(&line, 5, &format!("Cookie: {cookie}\r\n"), "a request no page of the console made");
    refused(&line, 0, &owner(&cookie), "the computer's own address");
    refused(&line, 6, &owner(&cookie), "another device with that cookie");
    refused(&line, 5, &format!("{}X-Fleet-Window: k\r\n", "X-Fleet-Page: tok\r\n"), "a key of a call window");
    // A second login: a listed device, signed in, whose login is not an owner's.
    let lists = json!({"console.owner_logins": ["other@example.invalid"], "console.owner_devices": ["sam@example.invalid/phone"], "console.worker_devices": ["build/worker"], "chat.owner_names": ["sam"]});
    line.console = Line::open(&line.root, lists, crate::registry::default_write_routes().clone(), (vec!["true".into()], 5070), &line.swapped, &line.caller);
    let second = line.sign_in(5);
    refused(&line, 5, &owner(&second), "a second login");
    assert_eq!(joined.load(Ordering::SeqCst), 0, "the browser was never joined");
    assert!(heard.try_recv().is_err());
}

#[test]
// danger: secret: what a person types into an agent's page can be a password
fn the_owner_presses_and_nothing_typed_or_shown_is_written_and_a_sign_out_ends_the_look() {
    let line = Line::new("web-owner", "http://127.0.0.1:9", crate::registry::default_write_routes().clone());
    let (_, heard) = browser(&line.root);
    let body = json!({"seat": "keeper"}).to_string();
    let raw = format!("{LOOK} HTTP/1.1\r\nHost: {0}:7433\r\nOrigin: http://{0}:7433\r\nSec-Fetch-Site: same-origin\r\nContent-Type: application/json\r\n{1}Content-Length: {2}\r\n\r\n{body}", tail_ip(1), owner(&line.cookie), body.len());
    let mut looking = Looking { request: Cursor::new(raw.into_bytes()), got: Vec::new(), once: Some(Box::new(|| {
        let answer = press(&line, json!({"kind": "text", "text": WORD}));
        assert_eq!(status(&answer), "200", "{answer}");
        // One message a character; the acks of pictures come between them.
        let mut typed = String::new();
        while typed.len() < WORD.len() {
            let message: Value = serde_json::from_str(&heard.recv_timeout(Duration::from_secs(60)).unwrap()).unwrap();
            typed.push_str(message["text"].as_str().unwrap_or(""));
        }
        assert_eq!(typed, WORD);
        let answer = press(&line, json!({"kind": "text", "text": WORD, "hidden": true}));
        assert_eq!(status(&answer), "200", "{answer}");
        for (other, what) in [(json!({"kind": "text", "text": "x", "url": "https://elsewhere.example/"}), "another address"),
            (json!({"kind": "click", "x": 1, "y": 1, "n": 1, "w": 801, "h": 600}), "another size"), (json!({"kind": "click", "x": 1, "y": 1, "n": 9, "w": 800, "h": 600}), "a picture never shown")] {
            let answer = press(&line, other);
            assert!(status(&answer) == "409" && answer.contains("Nothing was typed"), "{what}: {answer}");
        }
        let cookie = line.cookie.trim_start_matches("fleet_owner=");
        assert!(line.console.authority.sign_out_device(cookie).is_some());
        let answer = press(&line, json!({"kind": "text", "text": WORD}));
        assert_eq!(status(&answer), "403", "{answer}");
    })) };
    line.console.handle_peer(&mut looking, (IpAddr::V4(tail_ip(5)), 42_000).into(), ListenerKind::Tailnet).unwrap();
    assert!(looking.once.is_none(), "no picture came: {}", String::from_utf8_lossy(&looking.got));
    assert!(String::from_utf8_lossy(&looking.got).contains("You are signed out."), "{}", String::from_utf8_lossy(&looking.got));
    drop(looking);
    let mut written = String::new();
    files(&line.root, &mut written);
    assert!(written.contains("keeper \u{b7} shop.example \u{b7} typed 12 characters") && written.contains("opened its web page"), "the record: {written}");
    assert!(written.contains("shop.example \u{b7} typed a hidden text") && written.matches("typed 12 characters").count() == 1, "a hidden text is not counted: {written}");
    for (kept, what) in [(WORD, "typed text"), (PICTURE, "a picture"), ("token=HIDDEN", "the address")] { assert!(!written.contains(kept), "{what} was written"); }
}
