//! HTTP/1.1 framing, parsing and content coding.
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub headers: BTreeMap<String, String>,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// The headers the listener must not choose between: a second of one of these is refused, never picked by place.
const NO_CHOICE: [&str; 7] = ["origin", "cookie", "sec-fetch-site", "content-length", "content-type", "x-fleet-page", "x-fleet-device"];

pub(crate) fn is_doubled_header(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            continue;
        }
        let Some((name, _)) = line.split_once(':') else { continue };
        let key = name.trim().to_ascii_lowercase();
        if NO_CHOICE.contains(&key.as_str()) && !seen.insert(key) {
            return true;
        }
    }
    false
}

/// One HTTP/1.1 request as its bytes say: request line, then headers. A malformed line, a
/// doubled header the listener must not choose between, or no Host at all is `Err`.
pub(crate) fn parse_http_request(bytes: &[u8]) -> Result<HttpRequest, ()> {
    let request = parse_request(bytes)?;
    if !request.headers.contains_key("host") {
        return Err(());
    }
    Ok(request)
}

/// The request without the Host admission: the owner's door reaches this itself, and a missing Host is its own
/// 403 further on rather than a parse failure here.
pub(crate) fn parse_request(bytes: &[u8]) -> Result<HttpRequest, ()> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or(())?;
    if first.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(());
    }
    let parts = first.split(' ').collect::<Vec<_>>();
    if parts.len() != 3 || parts[2] != "HTTP/1.1" {
        return Err(());
    }
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(());
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let clean = value.trim().to_owned();
        if NO_CHOICE.contains(&key.as_str()) && headers.contains_key(&key) {
            return Err(());
        }
        if key == "host" && headers.contains_key("host") && headers.get("host") != Some(&clean) {
            headers.insert("host".into(), String::new());
        } else {
            headers.insert(key, clean);
        }
    }
    Ok(HttpRequest {
        method: parts[0].to_owned(),
        target: parts[1].to_owned(),
        headers,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub path: String,
    pub query: Map<String, Value>,
}

pub(crate) fn parse_target(input: &str) -> Option<Target> {
    if !input.starts_with('/') || input.starts_with("//") || input.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let (path_raw, query_raw) = input.split_once('?').unwrap_or((input, ""));
    let path = url_decode(path_raw);
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let mut query = Map::new();
    for pair in query_raw.split('&').filter(|x| !x.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(url_decode(key), Value::String(url_decode(value)));
    }
    Some(Target { path, query })
}

pub(crate) fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            let hi = hex_value(bytes[at + 1]);
            let lo = hex_value(bytes[at + 2]);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi << 4) | lo);
                at += 3;
                continue;
            }
        }
        out.push(if bytes[at] == b'+' { b' ' } else { bytes[at] });
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) enum HeadRead { Head { head: Vec<u8>, leftover: Vec<u8> }, TooLarge, Bad }

pub(crate) fn read_http_head<S: Read>(stream: &mut S, max_bytes: usize) -> io::Result<HeadRead> {
    let (mut bytes, mut chunk, limit) = (Vec::with_capacity(max_bytes.min(1024)), [0u8; 1024], max_bytes.saturating_add(1));
    loop {
        let want = limit.saturating_sub(bytes.len()).min(chunk.len());
        if want == 0 { return Ok(HeadRead::TooLarge); }
        let got = match stream.read(&mut chunk[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if got == 0 {
            return Ok(if bytes.is_empty() { HeadRead::Bad } else { HeadRead::Head { head: bytes, leftover: Vec::new() } });
        }
        let scan_from = bytes.len().saturating_sub(3);
        bytes.extend_from_slice(&chunk[..got]);
        if let Some(rel) = bytes[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let head_end = scan_from + rel + 4;
            if head_end > max_bytes { return Ok(HeadRead::TooLarge); }
            let leftover = bytes.split_off(head_end);
            return Ok(HeadRead::Head { head: bytes, leftover });
        }
        if bytes.len() > max_bytes { return Ok(HeadRead::TooLarge); }
    }
}

pub(super) fn drain_content_length<S: Read>(stream: &mut S, request: &HttpRequest, max_bytes: usize) {
    if let Some(size) = request
        .header("content-length")
        .and_then(|x| x.parse::<usize>().ok())
    {
        let to_read = size.min(max_bytes);
        if to_read > 0 {
            let mut buf = vec![0u8; to_read];
            let _ = stream.read_exact(&mut buf);
        }
    }
}

pub(super) fn drain_bounded<S: Read>(stream: &mut S, max_bytes: usize) {
    let mut buf = [0u8; 512];
    let mut left = max_bytes;
    while left > 0 {
        let want = left.min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => left = left.saturating_sub(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub extra_headers: String,
    pub head_only: bool,
}

impl HttpResponse {
    fn new(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Self { status, content_type: content_type.into(), body, extra_headers: String::new(), head_only: false }
    }

    pub(crate) fn plain(status: u16, text: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", format!("{text}\n").into_bytes())
    }

    pub(crate) fn json(status: u16, value: Value) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self::new(status, "application/json; charset=utf-8", body)
    }

    fn leave_out_what_stands(&mut self, request: &HttpRequest) {
        let redraw = request.header("sec-fetch-dest") == Some("empty") && request.header("sec-fetch-site") == Some("same-origin")
            && request.header("x-fleet-window").is_none();
        if !redraw || !self.content_type.starts_with("text/html") { return; }
        // The sheet, then behind `main` the palette and the page's script written into it, none of which a redraw runs or draws.
        for (after, open, shut) in [("<head>", "<style>", "</style>"), ("</main>", "<dialog id=\"palette\"", "</dialog>"), ("</main>", "<script>", "</script>")] {
            let find = |from: usize, what: &str| self.body[from..].windows(what.len().max(1)).position(|w| w.starts_with(what.as_bytes())).map(|at| from + at);
            let from = find(0, after).and_then(|at| find(at, open));
            if let Some((from, to)) = from.and_then(|from| Some((from, find(from, shut)? + shut.len()))) { self.body.drain(from..to); }
        }
    }

    /// Text goes packed to a browser that takes it so: `deflate`, which is the zlib form. An address another site's page made
    /// the browser open can put words of its own beside the page's key, and the packed size would say how much of the key they
    /// guess; so what holds words of the address goes plain unless this console's own page, or the owner himself, asked.
    pub(super) fn pack(&mut self, request: &HttpRequest) {
        self.leave_out_what_stands(request);
        let ours = matches!(request.header("sec-fetch-site"), Some("same-origin" | "none"));
        let may = match self.content_type.split(';').next().unwrap_or("") {
            "text/javascript" | "text/css" | "application/manifest+json" => true,
            "text/html" | "application/json" => ours || !request.target.trim_start_matches('/').contains(['/', '?']),
            _ => false,
        };
        if !may || self.body.len() < 1024 { return; }
        self.extra_headers.push_str("Vary: Accept-Encoding\r\n");
        if !takes_deflate(request.header("accept-encoding").unwrap_or("")) { return; }
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&self.body, 3);
        if packed.len() < self.body.len() {
            self.body = packed;
            self.extra_headers.push_str("Content-Encoding: deflate\r\n");
        }
    }
}

/// Whether an Accept-Encoding names `deflate` and not with a weight of nothing. `*` alone names no encoding: such a client gets
/// the plain text.
fn takes_deflate(offer: &str) -> bool {
    offer.split(',').any(|one| {
        let mut parts = one.split(';').map(str::trim);
        parts.next().is_some_and(|name| name.eq_ignore_ascii_case("deflate"))
            && parts.all(|p| p.to_ascii_lowercase().strip_prefix("q=").is_none_or(|q| q.parse::<f32>().is_ok_and(|q| q > 0.0)))
    })
}

/// How many seconds a browser may keep a connection for its next request: long enough to read a page and press on.
/// One that waits holds a worker and no place, and goes within 0.1 s when places get few.
pub(super) const KEPT_S: u64 = 60;

pub(super) fn stays_open() -> String { format!("Connection: keep-alive\r\nKeep-Alive: timeout={KEPT_S}\r\n") }

/// The head of an open stream.
pub(super) fn stream_head<S: Write>(stream: &mut S) -> io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\n\
                X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n";
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

pub(super) fn write_http_head<S: Write>(stream: &mut S, response: &HttpResponse, length: u64, strict_door_headers: bool) -> io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        426 => "Upgrade Required",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let security = if strict_door_headers {
        "Referrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\n"
    } else {
        ""
    };
    let end = if response.extra_headers.ends_with(&stays_open()) { "" } else { "Connection: close\r\n" };
    // A response that names its own Cache-Control in extra_headers (a file of ASSETS) replaces the no-store default:
    // two Cache-Control lines would be two answers to one question.
    let cache = if response.extra_headers.to_ascii_lowercase().contains("cache-control:") {
        ""
    } else {
        "Cache-Control: no-store\r\n"
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         {}X-Content-Type-Options: nosniff\r\n{}{}{end}\r\n",
        response.status,
        reason,
        response.content_type,
        length,
        cache,
        security,
        response.extra_headers
    )
}
