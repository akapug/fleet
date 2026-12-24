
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

/// What a direct-endpoint Claude start (`claude-native` with `endpoint`/`base_url`, no local proxy) adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectEndpoint {
    pub base_url: String,
    pub token_file: Option<String>,
}

impl Triple {
    /// `/bin/sh -c TOKEN_EXEC <token file> <words...>`: claude's words run with the bearer exported.
    pub fn wrap(&self, words: Vec<String>) -> Vec<String> {
        ["/bin/sh".to_owned(), "-c".to_owned(), TOKEN_EXEC.to_owned(), self.token_file.clone()].into_iter().chain(words).collect()
    }
}

/// The direct vendor URL a Claude seat record names (`endpoint`, else `base_url`), if non-empty.
pub fn direct_endpoint(record: &Map<String, Value>) -> Option<&str> {
    text(record, "endpoint").or_else(|| text(record, "base_url"))
}

/// Validate a direct-endpoint base URL: `https://` or `http://`, non-empty host, no userinfo/backslash/whitespace/control chars.
pub fn valid_endpoint_url(url: &str) -> Result<&str, String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| format!("endpoint {url:?} must start with https:// or http://"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') || host.contains('@') || url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
        return Err(format!("endpoint {url:?} is not a valid http(s) URL (no credentials, backslashes, or whitespace)"));
    }
    Ok(url)
}

fn valid_port(port: &str) -> bool {
    !port.is_empty() && !port.starts_with('0') && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else { return false };
        if !after.is_empty() && !after.strip_prefix(':').is_some_and(valid_port) {
            return false;
        }
        return addr == "::1";
    } else if authority.contains('[') || authority.contains(']') {
        return false;
    } else if let Some((h, port)) = authority.split_once(':') {
        if !valid_port(port) { return false; }
        h
    } else {
        authority
    };
    host == "127.0.0.1" || host == "localhost"
}

/// Whether URL is plain `http://` to this machine: a local proxy or gate, never a vendor.
pub fn on_loopback(url: &str) -> bool {
    url.strip_prefix("http://").is_some_and(|rest| is_loopback_authority(rest.split(['/', '?', '#']).next().unwrap_or("")))
}

/// Validate a direct-endpoint base URL when a bearer `token_file` is attached: requires `https://` or an exact
/// loopback `http://` authority (`127.0.0.1`, `localhost`, or `[::1]`, with optional valid `:port`).
pub fn valid_token_endpoint_url(url: &str) -> Result<&str, String> {
    let url = valid_endpoint_url(url)?;
    if url.starts_with("https://") {
        return Ok(url);
    }
    if on_loopback(url) {
        return Ok(url);
    }
    Err(format!(
        "endpoint {url:?} with token_file must use https:// or a loopback http:// address (127.0.0.1, localhost, or [::1])"
    ))
}

/// Direct-endpoint launch configuration for a non-proxy Claude seat, or `Ok(None)` for a plain Anthropic seat.
/// Fails closed if `endpoint`/`base_url` is malformed, if `token_file` is not absolute or lacks an endpoint, or if
/// `token_file` is paired with a non-loopback plain `http://` endpoint.
pub fn direct_triple(seat: &str, record: &Map<String, Value>) -> Result<Option<DirectEndpoint>, String> {
    let raw_ep = direct_endpoint(record);
    let raw_tok = text(record, "token_file");
    let Some(raw_ep) = raw_ep else {
        if raw_tok.is_some() {
            return Err(format!("{seat} names token_file without endpoint or base_url"));
        }
        return Ok(None);
    };
    let checked = if raw_tok.is_some() { valid_token_endpoint_url(raw_ep) } else { valid_endpoint_url(raw_ep) };
    let base_url = checked.map_err(|why| format!("{seat}: {why}"))?.to_owned();
    let token_file = match raw_tok {
        Some(path) if Path::new(path).is_absolute() && !path.chars().any(char::is_control) => Some(path.to_owned()),
        Some(path) => return Err(format!("{seat}: token_file {path:?} must be an absolute path")),
        None => None,
    };
    Ok(Some(DirectEndpoint { base_url, token_file }))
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

pub(crate) fn route_port(url: &str) -> Option<u16> {
    let digits = url.strip_prefix("http://127.0.0.1:")?;
    if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    digits.parse::<u32>().ok().filter(|p| (1..65_536).contains(p)).map(|p| p as u16)
}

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
