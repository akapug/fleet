//! A claude-proxy seat's start triple: where claude sends its requests (ANTHROPIC_BASE_URL, the seat's wall-hold front or its
//! proxy) and the 0600 file its bearer is read from at exec (gen3 harnesses.py `start_for`'s CLAUDE_PROXY branch and
//! `wallhold_url`). Its own module beside [`crate::proxy`] (gen3 proxy.py: find, start, confirm the proxy), since it ports
//! the start composer, not the proxy's lifecycle. Every refusal says why, so a seat is never started bare and never on a
//! front that did not prove its port (12-09: starts with neither came up "Not logged in").

use serde_json::{Map, Value};
use std::path::Path;

/// The shell words a claude-proxy start runs claude under: the bearer is read from its 0600 file (`$0`, the next argv word) at
/// exec and exported, then claude is exec'd with the rest. Only the file's PATH is ever in an argv, a plan, a log or a row.
pub const TOKEN_EXEC: &str = r#"ANTHROPIC_AUTH_TOKEN=$(cat -- "$0") && export ANTHROPIC_AUTH_TOKEN && exec "$@""#;

/// What a claude-proxy start adds to claude's own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triple {
    pub base_url: String,
    pub token_file: String,
}

impl Triple {
    /// `/bin/sh -c TOKEN_EXEC <token file> <words...>`: claude's words run with the bearer exported.
    pub fn wrap(&self, words: Vec<String>) -> Vec<String> {
        ["/bin/sh".to_owned(), "-c".to_owned(), TOKEN_EXEC.to_owned(), self.token_file.clone()].into_iter().chain(words).collect()
    }
}

/// One wall-front health probe: the JSON its `GET <path>` answers with status 200 inside `timeout_s`, else why not.
pub type Probe<'a> = &'a dyn Fn(u16, &str, f64) -> Result<Value, String>;

fn text<'r>(record: &'r Map<String, Value>, key: &str) -> Option<&'r str> {
    record.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The port a claude-proxy seat's requests go to: a proxy run outside fleet (`proxy_external`) on its record's `proxy_port` only;
/// otherwise the port its config.yaml names ([`crate::proxy::proxy_port`]), else its record's `proxy_port`.
pub fn start_port(record: &Map<String, Value>) -> Option<i64> {
    let recorded = || record.get("proxy_port").filter(|v| !v.is_boolean()).and_then(Value::as_i64);
    let port = if crate::proxy::external(record) { recorded() } else { crate::proxy::proxy_port(record).or_else(recorded) };
    port.filter(|p| (1..=65_535).contains(p))
}

/// `proxy.freeze_on_wall` as gen3 reads it (`home.setting(...) is True`): its catalog default (true) when no value resolves.
pub(crate) fn freeze_on_wall(setting: crate::proxy::Setting<'_>) -> bool {
    match setting("proxy.freeze_on_wall") { None | Some(Value::Null) => true, Some(v) => v == Value::Bool(true) }
}

/// The URL a route file names (its first 256 bytes, ASCII, trimmed), read without following a link and non-blocking, so a
/// link, a FIFO or a device names no front; Err says why it did not read.
pub(crate) fn route_url(route: &Path) -> Result<String, String> {
    use std::io::Read;
    let why = |e: std::io::Error| format!("its route {} did not read ({e})", route.display());
    let file = fleetd_infra::fs::open_no_follow(route, std::fs::OpenOptions::new().read(true), true).map_err(why)?;
    if !file.metadata().map_err(why)?.is_file() { return Err(format!("its route {} is not a regular file", route.display())); }
    let mut raw = Vec::with_capacity(256);
    file.take(256).read_to_end(&mut raw).map_err(why)?;
    std::str::from_utf8(&raw).ok().filter(|s| s.is_ascii()).map(|s| s.trim().to_owned())
        .ok_or_else(|| format!("its route {} is not ASCII", route.display()))
}

/// gen3 harnesses.py `FRONT_ROUTE` (`\Ahttp://127\.0\.0\.1:([0-9]{1,5})\Z`): the loopback port a route names.
pub(crate) fn route_port(url: &str) -> Option<u16> {
    let digits = url.strip_prefix("http://127.0.0.1:")?;
    if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    digits.parse::<u32>().ok().filter(|p| (1..65_536).contains(p)).map(|p| p as u16)
}

/// gen3 harnesses.py `wallhold_url`: the front `route` names when it answers NOW, on `proxy.freeze_front_health_path`, as the
/// `wallhold` front of `port`; else why not. One file read and one probe; it neither starts nor supervises a front.
fn wallhold_url(route: &str, port: i64, setting: crate::proxy::Setting<'_>, probe: Probe<'_>) -> Result<String, String> {
    let url = route_url(Path::new(route))?;
    let front = route_port(&url).ok_or_else(|| format!("its route names {url:?}, not http://127.0.0.1:<port>"))?;
    let path = match setting("proxy.freeze_front_health_path") { Some(Value::String(p)) => p, _ => "/_fleet/wallhold".to_owned() };
    if !path.starts_with('/') || path.chars().any(|c| c.is_control() || c == ' ') { return Err(format!("proxy.freeze_front_health_path {path:?} is no path")); }
    let wait = setting("proxy.freeze_front_probe_s").and_then(|v| v.as_f64()).filter(|f| f.is_finite()).unwrap_or(2.0);
    let doc = probe(front, &path, wait).map_err(|e| format!("{url}{path} did not answer ({e})"))?;
    if doc.get("front").and_then(Value::as_str) == Some("wallhold") && doc.get("upstream_port").and_then(Value::as_i64) == Some(port) { return Ok(url); }
    Err(format!("{url} answered as {}, not the wallhold front of port {port}", doc.get("front").map_or("nothing".into(), Value::to_string)))
}

/// The real [`Probe`]: one HTTP/1.1 GET to 127.0.0.1:`port`, `Connection: close`, at most 64 KiB of answer.
pub fn front_health(port: u16, path: &str, timeout_s: f64) -> Result<Value, String> {
    use std::io::{Read, Write};
    if !path.starts_with('/') || path.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("probe path {path:?} is no path"));
    }
    if !timeout_s.is_finite() { return Err(format!("probe timeout {timeout_s} is no number of seconds")); }
    let wait = fleetd_infra::time::safe_duration_secs(timeout_s.clamp(0.05, 60.0));
    let io = |e: std::io::Error| e.to_string();
    let mut stream = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), wait).map_err(io)?;
    stream.set_read_timeout(Some(wait)).map_err(io)?;
    stream.set_write_timeout(Some(wait)).map_err(io)?;
    // One write of the whole request: `write!` sends fragments, and a front that reads one segment answers a partial request.
    stream.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n").as_bytes()).map_err(io)?;
    let mut answer = Vec::new();
    stream.take(65_536 + 8_192).read_to_end(&mut answer).map_err(io)?;
    let at = answer.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no HTTP head")?;
    let status = std::str::from_utf8(&answer[..at]).ok().and_then(|h| h.lines().next()).unwrap_or("").to_owned();
    let mut words = status.split_whitespace();
    if !words.next().is_some_and(|v| v.starts_with("HTTP/1.")) || words.next() != Some("200") { return Err(format!("status {status:?}")); }
    serde_json::from_slice(&answer[at + 4..]).map_err(|e| format!("its answer is no JSON ({e})"))
}

/// The triple a claude-proxy start of `seat` carries, or why it is refused: a seat with no port is never started bare, and one whose
/// record names `front_route` while `proxy.freeze_on_wall` is on rides the front that proves its port or nothing, never the
/// proxy beneath it. The bearer is the `token` file in the proxy it rides (`proxy_dir`), else in its own `directory`.
pub fn start_triple(seat: &str, record: &Map<String, Value>, setting: crate::proxy::Setting<'_>, probe: Probe<'_>) -> Result<Triple, String> {
    let port = start_port(record).ok_or_else(|| format!("{seat} has no proxy port: no config.yaml carries one and its record names no proxy_port"))?;
    let dir = text(record, "proxy_dir").or_else(|| text(record, "directory"))
        .ok_or_else(|| format!("{seat} names no proxy directory (proxy_dir or directory), so no token file holds its proxy's bearer"))?;
    let base_url = match text(record, "front_route").filter(|_| freeze_on_wall(setting)) {
        Some(route) => wallhold_url(route, port, setting, probe).map_err(|why| format!(
            "{seat} has front_route {route} and proxy.freeze_on_wall is on, but the wall-hold front is unreachable or invalid: {why}"))?,
        None => format!("http://127.0.0.1:{port}"),
    };
    Ok(Triple { base_url, token_file: Path::new(dir).join("token").to_string_lossy().into_owned() })
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn front_health_refuses_crlf_and_whitespace_request_line_injection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}");
            }
        });
        let res = front_health(port, "/_fleet/wallhold HTTP/1.1\r\nX-Injected: yes\r\n\r\nGET /x", 0.5);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = srv.join();
        assert!(res.is_err(), "front_health must refuse CRLF/whitespace in path");
        assert!(front_health(port, "relative/path", 0.5).is_err());
    }
}
