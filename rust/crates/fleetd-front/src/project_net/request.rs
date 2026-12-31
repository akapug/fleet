//! One HTTP/1.1 CONNECT per client. Only the policy can select the peer.
use fleetd_seats::boxnet::Policy;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const MAX_HEADER: usize = 8192;
const HEADER_TIME: Duration = Duration::from_secs(5);
const CONNECT_TIME: Duration = Duration::from_secs(10);
const PLAIN: &str = "This proxy carries HTTPS alone (CONNECT): use an https:// address listed in seats.sandbox_destinations.\n";

pub(super) fn serve(mut client: UnixStream, policy: &Policy) -> io::Result<()> {
    client.set_write_timeout(Some(HEADER_TIME))?;
    let deadline = Instant::now() + HEADER_TIME;
    let mut buf = [0; MAX_HEADER];
    let target = read_header(&mut buf, deadline, |chunk, left| {
        client.set_read_timeout(Some(left))?;
        client.read(chunk)
    });
    let server = target.and_then(|(host, port)| {
        let pinned = policy
            .destination(host, port, |name, port| {
                let answers = (name, port).to_socket_addrs().map_err(|e| e.to_string())?;
                // Never truncate a mixed answer set into an allowed one.
                let addresses: Vec<_> = answers.take(65).collect();
                if addresses.len() > 64 {
                    return Err("too many addresses".into());
                }
                Ok(addresses)
            })
            .ok()?;
        TcpStream::connect_timeout(&pinned, CONNECT_TIME).ok()
    });
    let Some(server) = server else {
        if buf.split(|b| *b == b'\r').next().is_some_and(|line| line.windows(8).any(|w| w == b" http://")) {
            return refuse_plain(client);
        }
        return client.write_all(
            b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    };
    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    client.set_read_timeout(None)?;
    client.set_write_timeout(None)?;
    super::pump(client, server)
}

fn refuse_plain(mut client: UnixStream) -> io::Result<()> {
    write!(client, "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{PLAIN}", PLAIN.len())?;
    client.shutdown(Shutdown::Write)?;
    // Take the rest of a body still on its way, or closing on it cuts the answer off.
    let deadline = Instant::now() + HEADER_TIME;
    while let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
        client.set_read_timeout(Some(left))?;
        if matches!(client.read(&mut [0; 4096]), Ok(0) | Err(_)) { break; }
    }
    Ok(())
}

fn read_header(
    buf: &mut [u8; MAX_HEADER],
    deadline: Instant,
    mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
) -> Option<(&str, u16)> {
    let mut used: usize = 0;
    while used < buf.len() {
        let left = deadline.checked_duration_since(Instant::now())?;
        let n = read(&mut buf[used..], left).ok()?;
        if n == 0 || Instant::now() >= deadline {
            return None;
        }
        let start = used.saturating_sub(3);
        used += n;
        if buf[start..used].windows(4).any(|w| w == b"\r\n\r\n") {
            // A CONNECT client must wait for success before sending tunnel bytes.
            return parse(std::str::from_utf8(&buf[..used]).ok()?);
        }
    }
    None
}

fn parse(header: &str) -> Option<(&str, u16)> {
    let mut lines = header.strip_suffix("\r\n\r\n")?.split("\r\n");
    let authority = lines
        .next()?
        .strip_prefix("CONNECT ")?
        .strip_suffix(" HTTP/1.1")?;
    let (host, digits) = authority.split_once(':')?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || digits.starts_with('0')
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let port = digits.parse::<u16>().ok()?;
    let mut saw_host = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if !value.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return None;
        }
        let value = value.trim_matches(' ');
        match name.to_ascii_lowercase().as_str() {
            "host" if !saw_host && value == authority => saw_host = true,
            "user-agent" => (),
            "proxy-connection" | "connection" if value.eq_ignore_ascii_case("keep-alive") => (),
            _ => return None,
        }
    }
    saw_host.then_some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str = "CONNECT api.example:443 HTTP/1.1\r\nHost: api.example:443\r\n\r\n";

    #[test]
    fn exact_connect_authority_and_no_body_framing() {
        assert_eq!(parse(REQUEST), Some(("api.example", 443)));
        for target in [
            "", "x", "x:0", "x:+1", "x:0443", "x:65536", "x:443/", "a@x:443", "x :443", "x:443:80",
        ] {
            assert!(
                parse(&REQUEST.replace("api.example:443", target)).is_none(),
                "{target}"
            );
        }
        for bad in ["GET", "connect", "CONNECT "] {
            assert!(parse(&REQUEST.replace("CONNECT", bad)).is_none());
        }
        for field in [
            "",
            "Host: other:443",
            "Host: api.example:80",
            "Host: api.example:443\r\nHost: api.example:443",
            "Host: api.example:443\r\nContent-Length: 1",
            "Host: api.example:443\r\nTransfer-Encoding: chunked",
            "Host: api.example:443\r\n User-Agent: folded",
        ] {
            assert!(
                parse(&REQUEST.replace("Host: api.example:443", field)).is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn bounded_even_when_fragmented_or_incomplete() {
        let mut buf = [0; MAX_HEADER];
        let deadline = Instant::now() + HEADER_TIME;
        let mut input = REQUEST.as_bytes();
        assert_eq!(
            read_header(&mut buf, deadline, |out, _| input.read(&mut out[..1])),
            Some(("api.example", 443))
        );
        assert!(read_header(&mut buf, Instant::now() - HEADER_TIME, |_, _| panic!()).is_none());
        for text in [
            REQUEST.trim_end().to_owned(),
            format!("{REQUEST}extra"),
            REQUEST.replace("\r\n", "\n"),
            REQUEST.replace(
                "Host:",
                &format!("User-Agent: {}\r\nHost:", "x".repeat(MAX_HEADER)),
            ),
        ] {
            let mut input = text.as_bytes();
            assert!(read_header(&mut buf, deadline, |out, _| input.read(out)).is_none());
        }
    }
}
