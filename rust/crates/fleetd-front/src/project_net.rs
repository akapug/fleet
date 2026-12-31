//! A project's network lives exactly as long as its bwrap launch. The outside process alone
//! decides where to connect. Inside, the model sees a normal HTTPS proxy on its own loopback.
//! Neither a destination list nor a host network listener is shared between launches.
mod request;

use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_seats::boxnet::Policy;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

const SOCKET: &str = "/run/fleet-project/net";
const PROGRAM: &str = "/run/fleet-project/fleetd";
const SLOTS: usize = 64;
const BUSY: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 87\r\n\r\n\
    This project's proxy has all of its 64 calls open: end one of them, then ask it again.\n";
const IDLE: Duration = Duration::from_secs(300);

/// A child verb, not a service: returning from either supervisor exits that binary and
/// closes all its worker sockets, even if an agent left a request unfinished.
pub fn cli(args: &[String]) -> i32 {
    let result = match args {
        [mode, outside, program, rest @ ..] if mode == "--inside" => inside(outside, program, rest),
        [project, words, state, bwrap, rest @ ..] => outside(project, words, Path::new(state), bwrap, rest),
        _ => Err(io::Error::other("expected a project launch")),
    };
    result.unwrap_or_else(|why| {
        eprintln!("fleetd project-net: {why}; check bwrap and seats.sandbox_destinations before starting this agent");
        1
    })
}

fn network() -> io::Result<String> {
    Ok(fs::metadata("/proc/self/ns/net")?.ino().to_string())
}

struct Door(PathBuf);
impl Drop for Door {
    fn drop(&mut self) {
        // Only our own fresh directory, never recursive and never a preceding launch's path.
        let _ = fs::remove_file(self.0.join("net"));
        let _ = fs::remove_dir(&self.0);
    }
}

fn outside(project: &str, words: &str, state: &Path, bwrap: &str, args: &[String]) -> io::Result<i32> {
    let policy = Policy::for_project(project, &serde_json::from_str(words)?).map_err(io::Error::other)?;
    let split = args.iter().position(|a| a == "--").ok_or_else(|| io::Error::other("missing bwrap command"))?;
    let flags = &args[..split];
    if !state.is_absolute() || !Path::new(bwrap).is_absolute() || !flags.iter().any(|f| f == "--unshare-net")
        || args.len() <= split + 1 {
        return Err(io::Error::other("missing isolated project network or command"));
    }
    let dir = state.join("run").join(hex_encode(&random_bytes::<10>()?));
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let door = Door(dir);
    let path = door.0.join("net");
    let listener = UnixListener::bind(&path)?;
    let mut child = Command::new(bwrap);
    child.args(flags).arg("--ro-bind").arg(&path).arg(SOCKET)
        .arg("--ro-bind").arg(std::env::current_exe()?).arg(PROGRAM)
        .args(["--", PROGRAM, "project-net", "--inside"]).arg(network()?).args(&args[split + 1..]);
    supervise(child, move || {
        Ok(listener.accept()?.0)
    }, move |client| {
        let _ = request::serve(client, &policy);
    })
}

fn inside(outside: &str, program: &str, args: &[String]) -> io::Result<i32> {
    if outside == network()? {
        return Err(io::Error::other("the project still shares the host network"));
    }
    // Test the mount before starting the program. This empty request cannot select a destination.
    drop(UnixStream::connect(SOCKET)?);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let proxy = format!("http://{}", listener.local_addr()?);
    let mut child = Command::new(program);
    child.args(args);
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] { child.env(name, &proxy); }
    for name in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"] { child.env_remove(name); }
    supervise(child, move || {
        Ok(listener.accept()?.0)
    }, |client| {
        if let Ok(socket) = UnixStream::connect(SOCKET) { let _ = pump(socket, client); }
    })
}

fn supervise<C: Read + Write + AsRawFd>(
    mut child: Command,
    accept: impl Fn() -> io::Result<C> + Send + Sync + 'static,
    serve: impl Fn(C) + Send + Sync + 'static,
) -> io::Result<i32> {
    workers(accept, serve)?;
    let status = child.status()?;
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

// No per-connection threads or waiting queue in userspace. Workers block in accept while idle.
// One more worker than there are slots, so someone is always there to say that all are in use.
fn workers<C: Read + Write + AsRawFd>(
    accept: impl Fn() -> io::Result<C> + Send + Sync + 'static,
    serve: impl Fn(C) + Send + Sync + 'static,
) -> io::Result<()> {
    let shared = Arc::new((accept, serve, AtomicUsize::new(0)));
    for _ in 0..=SLOTS {
        let shared = shared.clone();
        std::thread::Builder::new().name("project-net".into()).spawn(move || loop {
            let (accept, serve, busy) = &*shared;
            match accept() {
                Ok(client) => {
                    if busy.try_update(SeqCst, SeqCst, |n| (n < SLOTS).then_some(n + 1)).is_ok() {
                        serve(client);
                        busy.fetch_sub(1, SeqCst);
                    } else {
                        turn_away(client);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(_) => break,
            }
        })?;
    }
    Ok(())
}

fn turn_away(mut client: impl Read + Write + AsRawFd) {
    // Take the request first: closing on unread bytes resets TCP, and the answer is lost.
    let asked = fleetd_infra::wait::ready(&[Some((client.as_raw_fd(), false))], Some(Duration::from_millis(250)));
    if asked.is_ok_and(|ready| ready[0]) { let _ = client.read(&mut [0; 8192]); }
    let _ = client.write_all(BUSY);
}

// The same bounded two-way wait as door_bridge::pump_bidirectional, with half closes in
// both directions: both sides here are sockets, and either may finish sending first.
#[derive(Default)]
struct Flow {
    bytes: Vec<u8>,
    sent: usize,
    done: bool,
}
impl Flow {
    fn interest(&self, from: i32, to: i32) -> Option<(i32, bool)> {
        (!self.done).then_some(if self.bytes.is_empty() { (from, false) } else { (to, true) })
    }
    fn step(&mut self, from: &mut impl Read, to: &mut impl Write, finish: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if self.bytes.is_empty() {
            self.bytes.resize(16384, 0);
            let got = from.read(&mut self.bytes);
            self.bytes.truncate(got.as_ref().copied().unwrap_or(0));
            if got? == 0 {
                self.done = true;
                finish()?;
            }
        } else {
            let n = to.write(&self.bytes[self.sent..])?;
            if n == 0 { return Err(io::ErrorKind::WriteZero.into()); }
            self.sent += n;
            if self.sent == self.bytes.len() { self.bytes.clear(); self.sent = 0; }
        }
        Ok(())
    }
}

fn pump(local: UnixStream, remote: TcpStream) -> io::Result<()> {
    local.set_nonblocking(true)?;
    remote.set_nonblocking(true)?;
    let (a, b) = (local.as_raw_fd(), remote.as_raw_fd());
    let (mut up, mut down) = (Flow::default(), Flow::default());
    while !up.done || !down.done {
        let ready = fleetd_infra::wait::ready(&[up.interest(a, b), down.interest(b, a)], Some(IDLE))?;
        if !ready[0] && !ready[1] { return Err(io::ErrorKind::TimedOut.into()); }
        let progress = |r: io::Result<()>| match r {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(()),
            other => other,
        };
        if ready[0] { progress(up.step(&mut &local, &mut &remote, || remote.shutdown(Shutdown::Write)))?; }
        if ready[1] { progress(down.step(&mut &remote, &mut &local, || local.shutdown(Shutdown::Write)))?; }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_the_host_namespace_before_starting_a_command() {
        let err = inside(&network().unwrap(), "unreachable", &[]).unwrap_err();
        assert!(err.to_string().contains("shares the host network"));
    }

    #[test]
    fn plain_http_is_told_the_way_out() {
        let policy = Policy::for_project("toy", &serde_json::json!(["toy=example.org:443"])).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        write!(client, "POST http://example.org/v1 HTTP/1.1\r\nHost: example.org\r\nContent-Length: 2\r\n\r\nhi").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        request::serve(server, &policy).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 403") && response.contains("use an https:// address"), "{response}");
    }

    #[test]
    fn the_call_past_the_last_slot_is_told_so_and_a_freed_slot_serves_again() {
        // TCP, as the agent reaches it: there a refusal can be lost to a reset.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let at = listener.local_addr().unwrap();
        workers(move || Ok(listener.accept()?.0), |mut client: TcpStream| {
            let _ = client.write_all(b"s");
            let _ = client.read_to_end(&mut Vec::new());
        }).unwrap();
        let open = || {
            let mut client = TcpStream::connect(at).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            client.write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\n").unwrap();
            let mut first = [0];
            client.read_exact(&mut first).unwrap();
            (first[0], client)
        };
        let mut held: Vec<_> = (0..SLOTS).map(|_| open()).collect();
        assert!(held.iter().all(|(first, _)| *first == b's'));
        for _ in 0..2 {
            let (first, mut client) = open();
            let mut said = vec![first];
            client.read_to_end(&mut said).unwrap();
            let said = String::from_utf8(said).unwrap();
            let (head, body) = said.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 503"), "{head}");
            assert!(head.ends_with(&format!("Content-Length: {}", body.len())), "{said}");
            assert!(body.contains(&format!("all of its {SLOTS} calls")), "{body}");
        }
        held.pop();
        // The freed worker counts itself out just after its client goes: ask until it has.
        assert!((0..1000).any(|_| open().0 == b's'), "no slot came free");
    }

    #[test]
    fn off_list_request_is_refused_on_the_socket_without_a_lookup() {
        let policy = Policy::for_project("toy", &serde_json::json!(["toy=example.org:443"])).unwrap();
        for name in ["127.0.0.1:443", "192.168.0.9:443", "else.example:443", "example.org:444"] {
            let (mut client, server) = UnixStream::pair().unwrap();
            write!(client, "CONNECT {name} HTTP/1.1\r\nHost: {name}\r\n\r\n").unwrap();
            request::serve(server, &policy).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 403"), "{name}");
        }
    }
}
