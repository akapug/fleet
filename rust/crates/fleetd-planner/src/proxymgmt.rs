//! One client for a CLIProxyAPI proxy's management routes (`/v0/management/*`), keyed by the proxy's own `mgmt.token`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

/// The largest answer one management call reads (the meter's usage queue pages are the biggest).
pub const MAX_BYTES: usize = 16 * 1024 * 1024;

/// A top-level `key: value` scalar of a proxy's `config.yaml`, named exactly once (quotes and a trailing ` #` comment
/// dropped); its value is never part of the error.
pub fn parse_top_scalar(text: &str, key: &str) -> Result<String, String> {
    let prefix = format!("{key}:");
    let found: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix(&prefix)).collect();
    if found.len() != 1 { return Err(format!("config names {key} {} times", found.len())); }
    let raw = found[0].trim();
    if let Some(q) = raw.chars().next().filter(|&c| c == '\'' || c == '"') {
        return raw[1..].find(q).map(|e| raw[1..1 + e].to_owned()).ok_or_else(|| format!("config {key}: unterminated quote"));
    }
    let val = raw.split(" #").next().unwrap_or(raw).trim();
    if val.is_empty() { Err(format!("config {key}: empty value")) } else { Ok(val.to_owned()) }
}

/// A secret file name that stays inside the proxy's own folder.
pub fn valid_secret_filename(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// The proxy folder's management secret (`secret_file`, trimmed), read without following a link. The error names the
/// file's fault, never its content.
pub fn read_secret(dir: &Path, secret_file: &str, max_bytes: u64) -> Result<String, String> {
    if !valid_secret_filename(secret_file) {
        return Err("management secret filename invalid".into());
    }
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&dir.join(secret_file), max_bytes, false)
        .map_err(|e| format!("management secret unreadable ({e})"))?;
    let secret = String::from_utf8_lossy(&bytes).trim().to_owned();
    if secret.is_empty() { Err("management secret empty".into()) } else { Ok(secret) }
}

/// A chunked HTTP body, decoded and bounded at `MAX_BYTES`.
pub fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, String> {
    let (mut out, mut pos) = (Vec::new(), 0);
    loop {
        let rel = body[pos..].windows(2).position(|w| w == b"\r\n").ok_or("malformed chunked response")?;
        let sz = usize::from_str_radix(std::str::from_utf8(&body[pos..pos + rel]).map_err(|_| "bad chunk")?.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk size")?;
        pos = pos.checked_add(rel).and_then(|n| n.checked_add(2)).ok_or("chunk offset overflow")?;
        if sz == 0 { break; }
        let data_end = pos.checked_add(sz).ok_or("chunk size overflow")?;
        let next = data_end.checked_add(2).ok_or("chunk size overflow")?;
        if next > body.len() || &body[data_end..next] != b"\r\n" { return Err("truncated chunk".into()); }
        if out.len().checked_add(sz).is_none_or(|n| n > MAX_BYTES) { return Err("chunked response too large".into()); }
        out.extend_from_slice(&body[pos..data_end]);
        pos = next;
    }
    Ok(out)
}

/// One management call on the loopback proxy at `port`: `method target` with the key in `X-Management-Key` and, for a
/// body, `Content-Type: application/json`. Answers (status, body). A target or secret that could split the request is
/// refused before any connection is opened.
pub fn call(port: u16, method: &str, target: &str, secret: &str, body: Option<&[u8]>, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    if !matches!(method, "GET" | "POST") {
        return Err("invalid management method".into());
    }
    if !target.starts_with('/') || target.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid management path".into());
    }
    if secret.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err("invalid management secret".into());
    }
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("management call failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Management-Key: {secret}\r\nConnection: close\r\n");
    if let Some(b) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    let mut wire = req.into_bytes();
    wire.extend_from_slice(body.unwrap_or_default());
    stream.write_all(&wire).map_err(|e| format!("management call failed: {e}"))?;
    let mut raw = Vec::new();
    stream.take((MAX_BYTES as u64).saturating_add(1)).read_to_end(&mut raw).map_err(|e| format!("management call failed: {e}"))?;
    if raw.len() > MAX_BYTES {
        return Err("management response too large".into());
    }
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("management response missing headers")?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let code: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let out = if chunked { decode_chunked(&raw[sep + 4..])? } else { raw[sep + 4..].to_vec() };
    Ok((code, out))
}
