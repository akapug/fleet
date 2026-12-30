
use crate::time::Deadline;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{mpsc, OnceLock};
use std::time::Duration;

/// A reply past this is not a model answer; it is a stream that failed to end.
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;

/// A completed POST's declared `Content-Type` (empty when the reply named none) and body.
pub struct Reply {
    pub content_type: String,
    pub body: Vec<u8>,
}

/// POST `body` to `url` with `headers` (each `Name: value`, no CR/LF — a header is one line or it is refused
/// before any socket opens), answering the reply's body on HTTP 200 and an error for anything else.
pub fn post(url: &str, body: &str, headers: &[(String, String)], timeout: Duration) -> std::io::Result<Vec<u8>> {
    post_reply(url, body, headers, timeout).map(|r| r.body)
}

pub fn post_reply(url: &str, body: &str, headers: &[(String, String)], timeout: Duration) -> std::io::Result<Reply> {
    post_reply_bytes(url, "application/json", body.as_bytes(), headers, timeout)
}

pub fn post_reply_bytes(url: &str, content_type: &str, body: &[u8], headers: &[(String, String)], timeout: Duration) -> std::io::Result<Reply> {
    post_while(url, content_type, body, headers, timeout, None)
}

/// How soon a request nobody wants any more is given up.
const WANTED_EVERY: Duration = Duration::from_millis(100);

/// The same, given up as soon as `wanted` says no: the connection closes, and a model server stops writing.
pub fn post_while(
    url: &str, content_type: &str, body: &[u8], headers: &[(String, String)], timeout: Duration, wanted: Option<&dyn Fn() -> bool>,
) -> std::io::Result<Reply> {
    let bad = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, why.to_string());
    // One budget for the request, name lookup, connect and all socket I/O.
    let deadline = Deadline::after(timeout).ok_or_else(|| bad("invalid HTTP timeout"))?;
    let rest = url.strip_prefix("http://").ok_or_else(|| bad("only an http:// endpoint is read"))?;
    let (host, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    if host.is_empty()
        || host.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'?' | b'#'))
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || content_type.bytes().any(|b| b == b'\r' || b == b'\n')
    {
        return Err(bad("invalid endpoint url or content type"));
    }
    let mut head = format!("POST {path} HTTP/1.0\r\nHost: {host}\r\nContent-Type: {content_type}\r\n");
    for (name, value) in headers {
        if name.is_empty()
            || name.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b':')
            || value.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            return Err(bad("a header name or value does not fit one request line"));
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let remaining = || match deadline.remaining() {
        Duration::ZERO => Err(io::Error::from(ErrorKind::TimedOut)),
        left => Ok(left),
    };
    let address = if host.contains(':') { host.to_string() } else { format!("{host}:80") };
    let addr = resolve(address, deadline)?;
    let mut s = TcpStream::connect_timeout(&addr, remaining()?)?;
    // One buffer for head and body, as before: a peer that answers after the head alone must not
    // find the body still unwritten — its early close would surface as a write error instead of the
    // reply it already sent.
    let mut request = head.into_bytes();
    request.extend_from_slice(body);
    let mut pending = request.as_slice();
    while !pending.is_empty() {
        s.set_write_timeout(Some(remaining()?))?;
        match s.write(pending) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => pending = &pending[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(socket_error(e)),
        }
    }
    let mut reply = Vec::new();
    let mut header_end = None;
    let mut expected: Option<usize> = None;
    let mut content_type = String::new();
    let mut buf = [0; 8192];
    loop {
        if wanted.is_some_and(|wanted| !wanted()) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        let left = remaining()?;
        s.set_read_timeout(Some(if wanted.is_some() { left.min(WANTED_EVERY) } else { left }))?;
        let limit = expected.map_or(buf.len(), |len| buf.len().min(len - reply.len()));
        let n = match s.read(&mut buf[..limit]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if wanted.is_some() && socket_error_kind(&e) == ErrorKind::TimedOut => continue,
            Err(e) => return Err(socket_error(e)),
        };
        let start = reply.len().saturating_sub(3);
        reply.extend_from_slice(&buf[..n]);
        if reply.len() > MAX_REPLY_BYTES {
            return Err(bad("http reply too large"));
        }
        if header_end.is_none() {
            let Some(pos) = reply[start..].windows(4).position(|w| w == b"\r\n\r\n") else { continue };
            let split = start + pos;
            header_end = Some(split);
            let headers = String::from_utf8_lossy(&reply[..split]);
            let mut lines = headers.lines();
            let status = lines.next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
            if status != "200" {
                return Err(io::Error::other(format!("HTTP {status}")));
            }
            for line in lines {
                let Some((name, value)) = line.split_once(':') else { continue };
                if content_type.is_empty() && name.eq_ignore_ascii_case("content-type") {
                    content_type = value.trim().to_owned();
                    continue;
                }
                if !name.eq_ignore_ascii_case("content-length") { continue; }
                let len = value.trim().parse::<usize>().map_err(|_| bad("invalid content length"))?;
                if len > MAX_REPLY_BYTES - split - 4 { return Err(bad("http reply too large")); }
                let end = split + 4 + len;
                if expected.is_some_and(|previous| previous != end) { return Err(bad("conflicting content lengths")); }
                expected = Some(end);
            }
        }
        if expected.is_some_and(|len| reply.len() >= len) { break; }
    }
    // A final read can return just beyond the deadline due to socket timer granularity.
    remaining()?;
    let split = header_end.ok_or_else(|| bad("no http reply"))?;
    if let Some(len) = expected {
        if reply.len() < len { return Err(ErrorKind::UnexpectedEof.into()); }
        reply.truncate(len);
    }
    Ok(Reply { content_type, body: reply[split + 4..].to_vec() })
}

// The OS resolver has no deadline. Numeric endpoints need no worker. For names, bound both the
// caller's wait and the outstanding lookups (one reader fan-out), even when the resolver stalls.
fn resolve(address: String, deadline: Deadline) -> io::Result<SocketAddr> {
    if let Ok(addr) = address.parse() { return Ok(addr); }
    type Query = (String, Deadline, mpsc::Sender<io::Result<SocketAddr>>);
    static RESOLVER: OnceLock<io::Result<mpsc::SyncSender<Query>>> = OnceLock::new();
    let resolver = RESOLVER.get_or_init(|| {
        let (send, requests) = mpsc::sync_channel::<Query>(12);
        std::thread::Builder::new().name("http-resolver".into()).spawn(move || {
            for (name, end, reply) in requests {
                if end.is_expired() { continue; }
                let addr = crate::dutyio::fold("http-resolver", || name.to_socket_addrs()).and_then(|mut addrs| {
                    addrs.next().ok_or_else(|| io::Error::new(ErrorKind::AddrNotAvailable, "no address"))
                });
                let _ = reply.send(addr);
            }
        })?;
        Ok(send)
    }).as_ref().map_err(|e| io::Error::new(e.kind(), "HTTP resolver unavailable"))?;
    let (send, receive) = mpsc::channel();
    resolver.try_send((address, deadline, send)).map_err(|_| io::Error::other("HTTP resolver unavailable or busy"))?;
    receive.recv_timeout(deadline.remaining()).map_err(|_| io::Error::from(ErrorKind::TimedOut))?
}

// On Unix a socket timeout can be reported as WouldBlock rather than TimedOut.
fn socket_error(e: io::Error) -> io::Error {
    if socket_error_kind(&e) != e.kind() { ErrorKind::TimedOut.into() } else { e }
}

fn socket_error_kind(e: &io::Error) -> ErrorKind {
    if e.kind() == ErrorKind::WouldBlock { ErrorKind::TimedOut } else { e.kind() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_retrying(stream: &mut std::net::TcpStream, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match stream.read(buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn closing_reply(reply: &'static [u8]) -> io::Result<Vec<u8>> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // A fixture holds what a test waits for longer than that wait (`testwait::HOLD`), never a guess at 2 s.
            stream.set_read_timeout(Some(crate::testwait::HOLD)).unwrap();
            assert!(read_retrying(&mut stream, &mut [0; 1024]).unwrap() > 0);
            stream.write_all(reply).unwrap();
        });
        let result = post(&format!("http://{addr}/"), "{}", &[], Duration::from_secs(1));
        server.join().unwrap();
        result
    }

    #[test]
    fn a_short_body_is_not_a_complete_answer() {
        let short = closing_reply(b"HTTP/1.0 200 OK\r\ncontent-length: 3\r\n\r\n{}");
        assert_eq!(short.unwrap_err().kind(), ErrorKind::UnexpectedEof);
        let conflict = closing_reply(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\ncontent-length: 2\r\n\r\n{}");
        assert_eq!(conflict.unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(closing_reply(b"HTTP/1.0 200 OK\r\n\r\n{}").unwrap(), b"{}");
        assert_eq!(closing_reply(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\n{}rest").unwrap(), b"{}");
        let error = closing_reply(b"HTTP/1.0 503 Busy\r\nContent-Length: 10\r\n\r\n");
        assert_eq!(error.unwrap_err().to_string(), "HTTP 503");
    }

    #[test]
    fn named_endpoints_share_the_request_deadline() {
        let expired = Deadline::after(Duration::ZERO).unwrap();
        assert_eq!(resolve("localhost:80".into(), expired).unwrap_err().kind(), ErrorKind::TimedOut);
        let addr = resolve("localhost:80".into(), Deadline::after(Duration::from_secs(2)).unwrap()).unwrap();
        assert!(addr.ip().is_loopback());
    }

    #[test]
    fn a_complete_answer_does_not_wait_for_the_peer_to_close() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // A fixture holds what a test waits for longer than that wait (`testwait::HOLD`), never a guess at 2 s.
            stream.set_read_timeout(Some(crate::testwait::HOLD)).unwrap();
            assert!(read_retrying(&mut stream, &mut [0; 1024]).unwrap() > 0);
            stream.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r").unwrap();
            stream.write_all(b"\n{}").unwrap();
            // The event is the caller's `done`; `testwait::patience` is that one limit, never a guess at 3 s.
            wait.recv_timeout(crate::testwait::patience()).unwrap();
        });
        let result = post(&format!("http://{addr}/"), "{}", &[], Duration::from_secs(1));
        done.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result.unwrap(), b"{}");
    }

    #[test]
    fn progress_does_not_restart_the_response_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // A fixture holds what a test waits for longer than that wait (`testwait::HOLD`), never a guess at 2 s.
            stream.set_read_timeout(Some(crate::testwait::HOLD)).unwrap();
            let mut buf = [0; 1024];
            assert!(read_retrying(&mut stream, &mut buf).unwrap() > 0);
            stream.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 12\r\n\r\n").unwrap();
            for byte in b"{          }" {
                std::thread::sleep(Duration::from_millis(50));
                if stream.write_all(&[*byte]).is_err() { break; }
            }
        });
        let result = post(&format!("http://{addr}/"), "{}", &[], Duration::from_millis(250));
        server.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }
}
