//! A one-shot HTTP/1.1 listener on 127.0.0.1 for wire tests: it accepts ONE connection, reads
//! the request through its declared Content-Length, answers a canned 200, and hands the request's
//! head and body back on a channel. For tests of a sender's quoting or headers — never pointed at
//! a real address (a wire that spends something, like a reset credit, is tested here only).
//!
//! A suite binary and a crate's unit tests include this file once each by path (the same way
//! wait.rs is shared), so the read loop stands once, not per test.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::mpsc::{channel, Receiver};
use std::thread::{spawn, JoinHandle};
use std::time::Duration;

/// One accepted request: the head through the blank line, and the declared body bytes.
pub type Served = (String, Vec<u8>);

/// Listen on 127.0.0.1:0 and answer ONE request with `200 OK` carrying `reply_body`. Returns the
/// address to aim the client at, the channel the request arrives on, and the server thread's join
/// handle. The thread ends after the exchange; a client that never comes leaves `rx` unanswered —
/// the caller's own event wait bounds that, never a guessed wall clock.
pub fn serve_once(reply_body: &'static str) -> (SocketAddr, Receiver<Served>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = channel();
    let server = spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else { return };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut data = Vec::new();
        let mut buf = [0u8; 8192];
        let at = loop {
            if let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
            if data.len() > 1 << 16 { return; }
        };
        let len: usize = {
            let head = String::from_utf8_lossy(&data[..at]);
            head.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if !k.trim().eq_ignore_ascii_case("content-length") { return None; }
                    v.trim().parse().ok()
                })
                .unwrap_or(0)
        };
        while data.len() < at + len {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        }
        let head = String::from_utf8_lossy(&data[..at]).into_owned();
        let _ = tx.send((head, data[at..data.len().min(at + len)].to_vec()));
        let _ = stream.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}", reply_body.len()).as_bytes(),
        );
    });
    (addr, rx, server)
}
