//! Probes and canaries each watched `claude-proxy` seat in the seat register (`planner.seats_dir` overlaid by
//! `planner.current_seats_dir`), folds per-seat and per-family upstream health into `<global>/.state/proxywatch.json`
//! and `.state/proxywatch.json.last-good` atomically under `.state/.proxywatch.lock`, carries unknown/rung keys
//! intact, and runs on duty 5's Bones clock (`Planner::bodies`).

use crate::board::LiveReader;
use crate::key429::walls::{self, QUOTA_WALL, RATE_LIMITED, UNKNOWN};
use crate::settings::Settings;
use crate::stated::parse_ts_epoch;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::fs::{read_no_follow, regular_files, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::tail::StatKey;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

pub(crate) const PASS_ID: &str = "timer:pass:proxywatch-pass";
pub(crate) const PASS_DOC: &str = "the proxywatch posting pass: probes and canaries watched claude-proxy seats into .state/proxywatch.json on proxywatch.interval_s and dark rechecks on proxywatch.dark_every_s";

const STATE_REL: &str = ".state/proxywatch.json";
const LAST_GOOD_REL: &str = ".state/proxywatch.json.last-good";
const LOCK_REL: &str = ".state/.proxywatch.lock";
const BAD_KEY: &str = "fleet-proxywatch-deliberately-invalid";
const CANARY_QUERY: &str = "fleet_canary=1";
const MAX_BODY: usize = 256 * 1024;
const SMALL_CONFIG_CAP: u64 = 1024 * 1024;
/// Upper bound on cached seat JSON / desired-down stat entries inside one resident `Pass`.
const SEAT_CACHE_MAX: usize = 2_048;

const HEALTHY: &str = "HEALTHY";
const DOWN: &str = "DOWN";
const PROXY_COOLDOWN: &str = "PROXY-COOLDOWN";
const HUB: &str = "HUB-NETWORK";

/// Keys rewritten by this pass; every other key in `.state/proxywatch.json` is kept intact and named in `carried`.
const PASS_OWNED: &[&str] = &[
    "ts", "proofs_at", "completed_at", "upstream", "canary_refusals",
    "proxy_runtime", "writer", "carried", "hub_fault", "quota_clear",
    crate::proxydrift::KEY,
];
const CARRIED_TURN_LATCH: &str = "a real-turn latch fleet 0.1's pass carries and does not re-measure";

fn json_obj(v: Value) -> Map<String, Value> {
    match v { Value::Object(m) => m, _ => Map::new() }
}

fn str_at<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

fn is_true(m: &Map<String, Value>, k: &str) -> bool {
    m.get(k) == Some(&Value::Bool(true))
}

fn i64_at(m: &Map<String, Value>, k: &str) -> Option<i64> {
    m.get(k).and_then(Value::as_i64)
}

fn f64_at(m: &Map<String, Value>, k: &str) -> Option<f64> {
    m.get(k).and_then(Value::as_f64)
}

fn prior_stamp(prior: &Map<String, Value>) -> Option<f64> {
    f64_at(prior, "proofs_at").or_else(|| f64_at(prior, "ts"))
}

fn since_of(before: &Map<String, Value>, keep: bool, now: f64) -> String {
    keep.then(|| str_at(before, "since")).flatten().map_or_else(|| walls::epoch_ts(now), str::to_owned)
}

fn copy_keys(src: &Map<String, Value>, dst: &mut Map<String, Value>, keys: &[&str]) {
    for &k in keys {
        if let Some(v) = src.get(k) { dst.insert(k.into(), v.clone()); }
    }
}

fn down_detail(reason: &str) -> String {
    format!("DOWN: {reason}; proxywatch does not probe or canary it")
}

fn down_seat(reason: &str, since: String) -> Value {
    json!({"state": DOWN, "detail": down_detail(reason), "since": since, "dark": false})
}

fn carry_turn_latch(mut before: Map<String, Value>) -> Map<String, Value> {
    before.insert("carried".into(), json!(CARRIED_TURN_LATCH));
    before
}

fn is_turn_reading(state: &str) -> bool {
    matches!(state, "TURN-STARVED" | "TURN-DEGRADED")
}

fn is_dark_state(state: &str) -> bool {
    matches!(
        state,
        "UPSTREAM-OVERLOADED" | "QUOTA-402" | "QUOTA-WALL" | "AUTH-401" | "AUTH-UNAVAILABLE"
            | "RATE-LIMITED" | "PROXY-COOLDOWN" | "PROXY-LOCAL-403" | "TIMEOUT-500"
            | "UPSTREAM-4XX" | "UPSTREAM-5XX" | "EMPTY200" | "MALFORMED200"
            | "TURN-STARVED" | "MODEL-UNAVAILABLE"
    )
}

fn collapse_ws(text: &str) -> String { text.split_whitespace().collect::<Vec<_>>().join(" ") }

fn one_line(text: &str, limit: Option<usize>) -> String {
    let flat = collapse_ws(text);
    match limit { Some(n) => flat.chars().take(n).collect(), None => flat }
}

#[cfg(target_os = "linux")]
fn hub_name() -> String {
    read_no_follow(Path::new("/proc/sys/kernel/hostname"), 1024, false)
        .ok()
        .and_then(|(bytes, _)| String::from_utf8_lossy(&bytes).trim().split('.').next().filter(|s| !s.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| "hub".to_owned())
}

#[cfg(not(target_os = "linux"))]
fn hub_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .or_else(|_| std::process::Command::new("/bin/hostname").output())
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
        })
        .and_then(|raw| raw.trim().split('.').next().filter(|s| !s.is_empty()).map(str::to_owned))
        .unwrap_or_else(|| "hub".to_owned())
}

fn local_last_error(code: u16, text: &str, origin: Option<&str>) -> Option<String> {
    if origin != Some("local") || code != 429 {
        return None;
    }
    let flat = one_line(text, None);
    let low = flat.to_ascii_lowercase();
    let needle = "last error:";
    let bytes = low.as_bytes();
    let mut from = 0;
    while let Some(pos) = low[from..].find(needle).map(|p| p + from) {
        let left_ok = pos == 0 || (!bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_');
        if left_ok {
            let rest = flat[pos + needle.len()..].trim();
            if !rest.is_empty() {
                return Some(rest.to_owned());
            }
        }
        from = pos + 1;
    }
    None
}

fn has_rate_words(low: &str) -> bool {
    low.contains("rate limit") || low.contains("per minute") || low.contains("too many requests")
}

fn classify(code: u16, text: &str, origin: Option<&str>) -> &'static str {
    if origin == Some("local") && code == 429 {
        if let Some(cause) = local_last_error(code, text, origin) {
            let state = walls::classify(i64::from(code), &cause);
            if state == QUOTA_WALL || (state == RATE_LIMITED && has_rate_words(&cause.to_ascii_lowercase())) {
                return state;
            }
        }
        return PROXY_COOLDOWN;
    }
    if origin == Some("local") && code == 403 {
        return "PROXY-LOCAL-403";
    }
    walls::classify(i64::from(code), text)
}

fn transport_error(text: &str) -> Option<String> {
    let raw = collapse_ws(text);
    let low = raw.to_ascii_lowercase();
    let mut best = [
        "dial tcp", "network is unreachable", "no route to host",
        "temporary failure in name resolution", "server misbehaving", "i/o timeout",
    ].iter().filter_map(|pat| low.find(pat)).min();
    if let Some(lpos) = low.find("lookup ") {
        if low.get(lpos..).is_some_and(|t| t.contains(" on ") && t.contains(": no such host")) {
            best = Some(best.map_or(lpos, |b| b.min(lpos)));
        }
    }
    let idx = best?;
    let chars: Vec<(usize, char)> = raw.char_indices().collect();
    let pos = chars.iter().position(|(b, _)| *b >= idx).unwrap_or(0);
    Some(chars[pos.saturating_sub(20)..(pos + 150).min(chars.len())].iter().map(|(_, c)| *c).collect())
}

fn redact_cause(cause: &str) -> String {
    let mut said = one_line(cause, None);
    for (pat, q) in [("\\\"message\\\"", "\\\""), ("\"message\"", "\"")] {
        if let Some(after) = said.find(pat).and_then(|p| said[p + pat.len()..].split_once(':')).map(|(_, r)| r.trim_start()) {
            if let Some(msg) = after.strip_prefix(q).and_then(|s| s.find(q).map(|e| s[..e].to_owned())) {
                said = msg;
                break;
            }
        }
    }
    // Redact URLs and emails so org ids / account handles never enter alerts.
    let joined = said.split_whitespace().map(|tok| {
        let low = tok.to_ascii_lowercase();
        if low.starts_with("http://") || low.starts_with("https://") { "<a link>" }
        else if tok.contains('@') && tok.contains('.') { "<account>" }
        else { tok }
    }).collect::<Vec<_>>().join(" ");
    one_line(joined.trim_end().trim_end_matches(['\\', '"', '}']), Some(240))
}

fn extract_pool_clause(full: &str) -> Option<String> {
    let pos = full.to_ascii_lowercase().find("cooling down (reset in ")?;
    let prefix = full[..pos].trim_end();
    let num_start = prefix.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    (num_start < prefix.len()).then(|| full[pos..].find(')').map(|close| full[num_start..=pos + close].to_owned())).flatten()
}

fn first_iso_instant(text: &str) -> Option<f64> {
    let b = text.as_bytes();
    for i in 0..b.len().saturating_sub(19) {
        if (b[i + 4], b[i + 7], b[i + 10], b[i + 13], b[i + 16]) != (b'-', b'-', b'T', b':', b':')
            || !b[i..i + 4].iter().all(u8::is_ascii_digit)
        {
            continue;
        }
        let mut end = i + 19;
        if b.get(end) == Some(&b'.') {
            end += 1;
            while b.get(end).is_some_and(u8::is_ascii_digit) { end += 1; }
        }
        if b.get(end) == Some(&b'Z') {
            end += 1;
        } else if matches!(b.get(end), Some(b'+' | b'-')) {
            end += 1;
            while b.get(end).is_some_and(|c| c.is_ascii_digit() || *c == b':') { end += 1; }
        } else {
            continue;
        }
        if let Some(ep) = parse_ts_epoch(&text[i..end]) { return Some(ep); }
    }
    None
}

fn answer_state(code: u16, payload: &[u8], origin: Option<&str>) -> (&'static str, String) {
    let decoded = String::from_utf8_lossy(payload);
    if let Some(boom) = transport_error(&decoded) {
        return (HUB, format!("HTTP {code}: the hub's own transport failure, not a vendor verdict: {}", one_line(&boom, Some(200))));
    }
    let full = one_line(&decoded, None);
    let state = classify(code, &full, origin);
    let mut text = one_line(&decoded, Some(300));
    if matches!(state, QUOTA_WALL | RATE_LIMITED) {
        if let Some(cause) = local_last_error(code, &full, origin) {
            let pool = extract_pool_clause(&full).map_or(String::new(), |p| format!(" {p}"));
            text = one_line(&format!("[fleet proxy: local refusal, nothing sent upstream]{pool} (last error: {})", redact_cause(&cause)), Some(300));
        }
    }
    (state, if text.is_empty() { format!("HTTP {code}") } else { format!("HTTP {code}: {text}") })
}

fn valid_message(payload: &[u8]) -> Option<String> {
    let body: Value = fleetd_infra::json::decode(payload).ok()?;
    let obj = body.as_object()?;
    if obj.contains_key("error")
        || obj.get("type").and_then(Value::as_str) != Some("message")
        || obj.get("role").and_then(Value::as_str) != Some("assistant")
        || !obj.get("content").is_some_and(Value::is_array)
    {
        return None;
    }
    let sr = match obj.get("stop_reason") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "None".to_owned(),
        Some(other) => other.to_string(),
    };
    Some(format!("message, stop_reason {sr}"))
}

fn decode_chunked(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < input.len() {
        let Some(crlf) = input[i..].windows(2).position(|w| w == b"\r\n") else { break };
        let len_str = String::from_utf8_lossy(&input[i..i + crlf]);
        let hex = len_str.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else { break };
        i += crlf + 2;
        if chunk_len == 0 {
            break;
        }
        let end = i.saturating_add(chunk_len).min(input.len());
        out.extend_from_slice(&input[i..end]);
        i = end;
        if input.get(i..i + 2) == Some(b"\r\n") {
            i += 2;
        }
        if out.len() > MAX_BODY + 1 {
            out.truncate(MAX_BODY + 1);
            break;
        }
    }
    out
}

fn is_timeout_err(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

type HttpReply = (u16, BTreeMap<String, String>, Vec<u8>);

fn http_post_loopback(
    port: u16,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout_s: f64,
) -> Result<HttpReply, (bool, String)> {
    if path.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n' | b' ' | b'\t'))
        || headers
            .iter()
            .any(|(k, v)| k.bytes().chain(v.bytes()).any(|b| matches!(b, 0 | b'\r' | b'\n')))
    {
        return Err((false, "invalid HTTP request target or header".to_owned()));
    }
    let secs = if timeout_s.is_finite() { timeout_s } else { 15.0 };
    let timeout = fleetd_infra::time::safe_duration_secs(secs.clamp(0.1, 3600.0));
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| (is_timeout_err(&e), e.to_string()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(k);
        req.push_str(": ");
        req.push_str(v);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    let mut wire = req.into_bytes();
    wire.extend_from_slice(body);
    stream.write_all(&wire).map_err(|e| (is_timeout_err(&e), e.to_string()))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let cap = MAX_BODY + 16 * 1024;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > cap {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err((is_timeout_err(&e), e.to_string())),
        }
    }

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| (false, "malformed HTTP response".to_owned()))?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().ok_or_else(|| (false, "missing HTTP status line".to_owned()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| (false, format!("bad HTTP status line: {status_line}")))?;
    let mut resp_headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            resp_headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let body_raw = &raw[split + 4..];
    let body_out = if resp_headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(body_raw)
    } else {
        body_raw.to_vec()
    };
    Ok((status, resp_headers, body_out))
}

fn post_json_timed(port: u16, path: &str, headers: &[(&str, &str)], payload: Value, timeout_s: f64) -> (Result<HttpReply, (bool, String)>, i64) {
    let body = fleetd_infra::json::encode(&payload).unwrap_or_default();
    let t0 = Instant::now();
    (http_post_loopback(port, path, headers, &body, timeout_s), t0.elapsed().as_millis() as i64)
}

fn timed_out(is_to: bool, ms: i64, timeout_s: f64) -> bool {
    is_to || (ms as f64) >= timeout_s * 1000.0 - 100.0
}

/// Unauthenticated probe with an invalid key: a healthy proxy refuses 401/403.
fn probe_http(port: u16, timeout_s: f64) -> (String, String, i64) {
    let auth = format!("Bearer {BAD_KEY}");
    let path = format!("/v1/chat/completions?{CANARY_QUERY}");
    let body = json!({"model": "probe", "max_tokens": 1, "messages": [{"role": "user", "content": "ping"}]});
    match post_json_timed(port, &path, &[("Content-Type", "application/json"), ("Authorization", &auth)], body, timeout_s) {
        (Ok((code, _, _)), ms) if matches!(code, 401 | 403) => ("healthy".into(), format!("HTTP {code}: refused an invalid key correctly"), ms),
        (Ok((200, _, payload)), ms) if payload.len() < 64 => ("EMPTY200".into(), format!("answered 200 with a {}-byte body to an INVALID key", payload.len()), ms),
        (Ok((code, _, _)), ms) => ("ok".into(), format!("HTTP {code}"), ms),
        (Err((is_to, _)), ms) if timed_out(is_to, ms, timeout_s) => ("hang".into(), format!("no response in {timeout_s}s, measured at the endpoint"), ms),
        (Err((_, err)), ms) => ("down".into(), err, ms),
    }
}

/// Authenticated canary request through the seat's loopback proxy. `key` is never logged.
fn canary_http(port: u16, key: &str, model: &str, timeout_s: f64, tokens: i64) -> (String, String, i64) {
    let auth = format!("Bearer {key}");
    let path = format!("/v1/messages?beta=true&{CANARY_QUERY}");
    let body = json!({"model": model, "max_tokens": tokens, "messages": [{"role": "user", "content": "Reply with exactly OK"}]});
    let hdrs_in = [("Content-Type", "application/json"), ("Anthropic-Version", "2023-06-01"), ("Authorization", &auth)];
    match post_json_timed(port, &path, &hdrs_in, body, timeout_s) {
        (Ok((code, _, payload)), ms) if (200..300).contains(&code) => {
            if payload.len() > MAX_BODY {
                ("OVERSIZE".into(), format!("HTTP {code} body exceeded the canary cap of {MAX_BODY} bytes"), ms)
            } else if payload.iter().all(u8::is_ascii_whitespace) {
                ("EMPTY200".into(), format!("HTTP {code} with an empty body"), ms)
            } else if transport_error(&String::from_utf8_lossy(&payload)).is_some() {
                let (st, det) = answer_state(code, &payload, None);
                (st.into(), det, ms)
            } else if let Some(ok) = valid_message(&payload) {
                (HEALTHY.into(), format!("HTTP {code} {ok}"), ms)
            } else {
                ("MALFORMED200".into(), format!("HTTP {code} whose envelope the canary cannot parse: {}", one_line(&String::from_utf8_lossy(&payload), Some(120))), ms)
            }
        }
        (Ok((code, hdrs, payload)), ms) => {
            let (st, det) = answer_state(code, &payload, hdrs.get("x-cpa-refusal-origin").map(String::as_str));
            (st.into(), det, ms)
        }
        (Err((is_to, _)), ms) if timed_out(is_to, ms, timeout_s) => ("CLIENT-TIMEOUT".into(), format!("no complete answer in {timeout_s}s"), ms),
        (Err((_, err)), ms) => (UNKNOWN.into(), err, ms),
    }
}

fn read_utf8_no_follow(path: &Path, max_bytes: u64) -> Option<String> {
    match read_no_follow(path, max_bytes, false) {
        Ok((bytes, _)) => String::from_utf8(bytes).ok(),
        Err(_) => None,
    }
}

fn seat_proxy_dir(rec: &Map<String, Value>) -> Option<PathBuf> {
    rec.get("proxy_dir")
        .or_else(|| rec.get("directory"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Parse `port` and the first `api-keys` entry from `<proxy_dir>/config.yaml` in ONE file read.
fn proxy_config(rec: &Map<String, Value>) -> Option<(Option<u16>, Option<String>)> {
    let raw = read_utf8_no_follow(&seat_proxy_dir(rec)?.join("config.yaml"), SMALL_CONFIG_CAP)?;
    let mut port = None;
    let mut key = None;
    let mut inside_keys = false;
    for line in raw.lines() {
        if port.is_none() {
            if let Some(rest) = line.strip_prefix("port:") {
                if let Ok(p) = rest.trim().parse::<u16>() {
                    port = Some(p);
                }
            }
        }
        if key.is_none() {
            let stripped = line.trim();
            if stripped == "api-keys:" {
                inside_keys = true;
            } else if inside_keys && !stripped.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
                inside_keys = false;
            } else if inside_keys {
                if let Some(rest) = stripped.strip_prefix("- ") {
                    let k = rest.trim().trim_matches('"').trim_matches('\'');
                    if !k.is_empty() {
                        key = Some(k.to_owned());
                    }
                }
            }
        }
        if port.is_some() && key.is_some() {
            break;
        }
    }
    Some((port, key))
}

fn stat_regular_no_follow(path: &Path) -> std::io::Result<Option<StatKey>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(Some(StatKey {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        })),
        Ok(_) => Err(std::io::Error::new(ErrorKind::InvalidInput, "not a regular file")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn home_model(rec: &Map<String, Value>) -> Option<String> {
    let home = rec.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let raw = read_utf8_no_follow(&Path::new(home).join("settings.json"), SMALL_CONFIG_CAP)?;
    let doc: Value = fleetd_infra::json::decode(raw.as_bytes()).ok()?;
    let model = doc.get("model")?.as_str()?.trim();
    if model.is_empty() {
        return None;
    }
    if model.ends_with(']') {
        if let Some(idx) = model.rfind('[') {
            let trimmed = model[..idx].trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    Some(model.to_owned())
}

fn word_map(words: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for w in words {
        if let Some((k, v)) = w.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            if !k.is_empty() && !v.is_empty() {
                out.entry(k.to_owned()).or_insert_with(|| v.to_owned());
            }
        }
    }
    out
}

pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti, mut star, mut mti) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            mti += 1;
            ti = mti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_family_map<'a>(table: &'a BTreeMap<String, String>, family: &str) -> Option<&'a str> {
    if let Some(v) = table.get(family) {
        return Some(v.as_str());
    }
    table.iter().find_map(|(pat, val)| ((pat.contains('*') || pat.contains('?')) && glob_match(pat, family)).then_some(val.as_str()))
}

fn match_family_list(list: &[String], family: &str) -> bool {
    list.iter().any(|x| x == family || ((x.contains('*') || x.contains('?')) && glob_match(x, family)))
}

fn parse_span_s(raw: &str) -> Option<f64> {
    let s = raw.trim();
    let (n, mult) = if let Some(v) = s.strip_suffix('s') { (v, 1.0) }
    else if let Some(v) = s.strip_suffix('m') { (v, 60.0) }
    else if let Some(v) = s.strip_suffix('h') { (v, 3600.0) }
    else if let Some(v) = s.strip_suffix('d') { (v, 86_400.0) }
    else { (s, 1.0) };
    let v = n.trim().parse::<f64>().ok()?;
    (v.is_finite() && v > 0.0).then_some(v * mult)
}

#[derive(Clone, Debug)]
struct PassConfig {
    pass_enabled: bool,
    first_delay_s: f64,
    dark_every_s: f64,
    pass_period_s: f64,
    max_age_s: f64,
    probe_timeout_s: f64,
    canary_timeout_s: f64,
    canary_reply_cap: i64,
    canary_workers: usize,
    canary_models: Vec<String>,
    canary_skip_families: Vec<String>,
    record_max_bytes: u64,
    lock_wait_s: f64,
    lock_poll_s: f64,
}

impl PassConfig {
    fn from_settings(s: &Settings) -> Self {
        let mut period_s = s.number("proxywatch.interval_s").unwrap_or(900.0).max(10.0);
        let pass_unit = s.text("burn.pass_unit");
        for word in s.words("timerhealth.cadence") {
            if let Some((raw_stem, raw_span)) = word.split_once('=') {
                let stem = raw_stem.trim().strip_suffix(".timer").unwrap_or(raw_stem.trim());
                if stem == pass_unit {
                    if let Some(got) = parse_span_s(raw_span) {
                        period_s = got.max(10.0);
                        break;
                    }
                }
            }
        }
        let margin_s = s.number("proxywatch.cache_fresh_margin_s").unwrap_or(600.0).max(0.0);
        Self {
            pass_enabled: s.flag("proxywatch.pass_enabled"),
            first_delay_s: s.number("proxywatch.first_delay_s").unwrap_or(30.0).max(1.0),
            dark_every_s: s.number("proxywatch.dark_every_s").unwrap_or(60.0).max(1.0),
            pass_period_s: period_s,
            max_age_s: period_s * 2.0 + margin_s,
            probe_timeout_s: s.number("proxywatch.probe_timeout_s").unwrap_or(6.0).clamp(1.0, 120.0),
            canary_timeout_s: s.number("proxywatch.canary_timeout_s").unwrap_or(30.0).clamp(1.0, 300.0),
            canary_reply_cap: (s.number("proxywatch.canary_reply_cap").unwrap_or(8.0) as i64).clamp(1, 64),
            canary_workers: (s.number("proxywatch.canary_workers").unwrap_or(16.0) as i64).clamp(1, 32) as usize,
            canary_models: s.words("proxywatch.canary_models"),
            canary_skip_families: s.words("proxywatch.canary_skip_families"),
            record_max_bytes: s.number("burn.record_max_bytes").unwrap_or(16_777_216.0).max(1024.0) as u64,
            lock_wait_s: s.number("planner.settings_lock_wait_s").unwrap_or(5.0).max(0.1),
            lock_poll_s: s.number("planner.settings_lock_poll_s").unwrap_or(0.02).max(0.005),
        }
    }
}

#[derive(Clone, Debug)]
struct SeatRow {
    seat: String,
    family: String,
    record: Map<String, Value>,
    down: Option<String>,
}

#[derive(Clone, Debug)]
struct MeasureResult {
    state: String,
    detail: String,
    ms: Option<i64>,
    sent: usize,
    unprobed: bool,
    /// True only when `unprobed` depends on whether the seat's process is awake (missing port or probe `down`).
    needs_awake: bool,
}

impl MeasureResult {
    fn of(state: impl Into<String>, detail: impl Into<String>, ms: Option<i64>, sent: usize, unprobed: bool, needs_awake: bool) -> Self {
        Self { state: state.into(), detail: detail.into(), ms, sent, unprobed, needs_awake }
    }
}

#[derive(Clone, Debug, Default)]
struct PassOutcome {
    #[cfg_attr(not(test), allow(dead_code))]
    canaries: usize,
    written: bool,
}

type ProbeFn = Arc<dyn Fn(u16, f64) -> (String, String, i64) + Send + Sync>;
type CanaryFn = Arc<dyn Fn(u16, &str, &str, f64, i64) -> (String, String, i64) + Send + Sync>;

/// Duty 10's resident proxywatch pass on duty 5's clock.
pub(crate) struct Pass {
    root: PathBuf,
    program: Option<LiveReader>,
    /// The owner push and the room post the Codex reset's notices go through (bound by the front).
    push: Option<crate::Push>,
    notice_post: Option<crate::NoticePost>,
    probe_fn: ProbeFn,
    canary_fn: CanaryFn,
    run_lock: Arc<Mutex<()>>,
    last_full: Option<f64>,
    prior_cache: Option<(StatKey, Map<String, Value>)>,
    /// Bounded stat-keyed cache of seat JSON files (`None` for non-`claude-proxy` / minted records so they cost ~0 bytes).
    seat_cache: BTreeMap<PathBuf, (StatKey, Option<Map<String, Value>>)>,
    /// Bounded stat-keyed cache of `<proxy_dir>/desired-down.json` reasons.
    down_cache: BTreeMap<PathBuf, (StatKey, String)>,
    /// The drift rung's fold and clock (crate::proxydrift), and how it starts the collector's unit.
    drift: crate::proxydrift::Drift,
    drift_start: fn(&str) -> Option<String>,
}

impl Pass {
    pub(crate) fn new(root: &Path, program: Option<LiveReader>) -> Self {
        Self {
            root: root.to_path_buf(),
            program,
            push: None,
            notice_post: None,
            probe_fn: Arc::new(probe_http),
            canary_fn: Arc::new(canary_http),
            run_lock: Arc::new(Mutex::new(())),
            last_full: None,
            prior_cache: None,
            seat_cache: BTreeMap::new(),
            down_cache: BTreeMap::new(),
            drift: crate::proxydrift::Drift::default(),
            drift_start: crate::proxydrift::start_unit,
        }
    }

    #[cfg(test)]
    fn with_probes(mut self, probe: ProbeFn, canary: CanaryFn) -> Self {
        self.probe_fn = probe;
        self.canary_fn = canary;
        self
    }

    /// Bind the doors the Codex reset's notices go through.
    pub(crate) fn with_notice_doors(mut self, push: Option<crate::Push>, post: Option<crate::NoticePost>) -> Self {
        (self.push, self.notice_post) = (push, post);
        self
    }

    /// Initial Bones clock delay: waits out a fresh record's remaining period so restarts do not burn extra canaries,
    /// while a missing or stale record runs after `proxywatch.first_delay_s`.
    pub(crate) fn first_delay(root: &Path) -> Duration {
        let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
        let cfg = PassConfig::from_settings(&s);
        let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
        let prior = read_prior_doc(&root.join(STATE_REL), cfg.record_max_bytes).unwrap_or_default();
        let delay = prior_stamp(&prior).map_or(cfg.first_delay_s, |lf| {
            cfg.first_delay_s.max(cfg.dark_every_s.min(cfg.pass_period_s - (now - lf)).max(1.0))
        });
        fleetd_infra::time::safe_duration_secs(delay.max(1.0))
    }

    fn next_delay(&self, cfg: &PassConfig, now: f64) -> Duration {
        let until_full = match self.last_full {
            Some(lf) => cfg.pass_period_s - (now - lf),
            None => cfg.first_delay_s,
        };
        fleetd_infra::time::safe_duration_secs(cfg.dark_every_s.min(until_full).max(1.0))
    }

    fn read_prior_cached(&mut self, state_path: &Path, max_bytes: u64) -> Result<Map<String, Value>, String> {
        let err = |e: &dyn std::fmt::Display| format!("the proxywatch record does not read ({e}); a corrupt record is never an empty latch");
        match stat_regular_no_follow(state_path) {
            Ok(None) => {
                self.prior_cache = None;
                Ok(Map::new())
            }
            Err(e) => {
                self.prior_cache = None;
                Err(err(&e))
            }
            Ok(Some(key)) => {
                if let Some((cached_key, doc)) = &self.prior_cache {
                    if *cached_key == key {
                        return Ok(doc.clone());
                    }
                }
                let doc = read_prior_doc(state_path, max_bytes)?;
                self.prior_cache = Some((key, doc.clone()));
                Ok(doc)
            }
        }
    }

    fn seat_down(&mut self, rec: &Map<String, Value>) -> Option<String> {
        if let Some(d) = rec.get("desired_down").and_then(Value::as_object) {
            let reason = d.get("reason").or_else(|| d.get("because")).and_then(Value::as_str).unwrap_or("desired-down");
            return Some(reason.to_owned());
        }
        let dir = seat_proxy_dir(rec)?;
        let down_path = dir.join("desired-down.json");
        let key = match stat_regular_no_follow(&down_path) {
            Ok(Some(k)) => k,
            Ok(None) => {
                self.down_cache.remove(&down_path);
                return None;
            }
            Err(_) => {
                self.down_cache.remove(&down_path);
                return Some("desired-down".to_owned());
            }
        };
        if let Some((cached_key, reason)) = self.down_cache.get(&down_path) {
            if *cached_key == key {
                return Some(reason.clone());
            }
        }
        let bytes = match read_no_follow(&down_path, SMALL_CONFIG_CAP, false) {
            Ok((b, _)) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.down_cache.remove(&down_path);
                return None;
            }
            Err(_) => return Some("desired-down".to_owned()),
        };
        let reason = fleetd_infra::json::decode::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("reason").or_else(|| v.get("because")).and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "desired-down".to_owned());
        if !self.down_cache.contains_key(&down_path) && self.down_cache.len() >= SEAT_CACHE_MAX {
            if let Some(first) = self.down_cache.keys().next().cloned() {
                self.down_cache.remove(&first);
            }
        }
        self.down_cache.insert(down_path, (key, reason.clone()));
        Some(reason)
    }

    fn census(&mut self, s: &Settings, cfg: &PassConfig, prior: &Map<String, Value>) -> Vec<SeatRow> {
        // When `proxywatch.canary_models` is empty (the shipped generic default), watch every registered
        // `claude-proxy` family rather than filtering to a site allowlist; non-empty restricts as before.
        let watch_all = cfg.canary_models.is_empty();
        let mut watched: Vec<String> = word_map(&cfg.canary_models).into_keys().collect();
        watched.extend(cfg.canary_skip_families.iter().cloned());
        if let Some(up) = prior.get("upstream").and_then(Value::as_object) {
            watched.extend(up.keys().cloned());
        }
        let mut dirs = vec![s.path(&self.root, "planner.seats_dir")];
        let current = s.text("planner.current_seats_dir");
        if !current.is_empty() {
            dirs.push(self.root.join(current));
        }
        let mut by_seat: BTreeMap<String, Option<Map<String, Value>>> = BTreeMap::new();
        let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for dir in dirs {
            let Ok(files) = regular_files(&dir) else { continue };
            for path in files {
                let Some(stem) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")).map(str::to_owned) else { continue };
                let Ok(Some(key)) = stat_regular_no_follow(&path) else { continue };
                seen_paths.insert(path.clone());
                let cached = self.seat_cache.get(&path).filter(|(k, _)| *k == key).map(|(_, v)| v.clone());
                let parsed = match cached {
                    Some(v) => v,
                    None => {
                        let Ok((raw, _)) = read_no_follow(&path, cfg.record_max_bytes, false) else { continue };
                        let Ok(Value::Object(rec)) = fleetd_infra::json::decode::<Value>(&raw) else { continue };
                        let keep = rec.get("harness").and_then(Value::as_str) == Some("claude-proxy")
                            && rec.get("source").and_then(Value::as_str) != Some("minted")
                            && rec.get("family").and_then(Value::as_str).is_some_and(|f| !f.is_empty());
                        let entry = keep.then_some(rec);
                        if !self.seat_cache.contains_key(&path) && self.seat_cache.len() >= SEAT_CACHE_MAX {
                            if let Some(first) = self.seat_cache.keys().next().cloned() {
                                self.seat_cache.remove(&first);
                            }
                        }
                        self.seat_cache.insert(path, (key, entry.clone()));
                        entry
                    }
                };
                by_seat.insert(stem, parsed);
            }
        }
        self.seat_cache.retain(|p, _| seen_paths.contains(p));
        let mut rows = Vec::new();
        for (seat, maybe_rec) in by_seat {
            let Some(rec) = maybe_rec else { continue };
            let Some(family) = rec.get("family").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned) else { continue };
            if !watch_all && !match_family_list(&watched, &family) {
                continue;
            }
            let down = self.seat_down(&rec);
            rows.push(SeatRow { seat, family, record: rec, down });
        }
        rows
    }

    fn measure(&self, row: &SeatRow, cfg: &PassConfig) -> MeasureResult {
        if let Some(reason) = &row.down {
            return MeasureResult::of(DOWN, down_detail(reason), None, 0, false, false);
        }
        let Some((Some(port), cfg_key)) = proxy_config(&row.record) else {
            return MeasureResult::of(UNKNOWN, "no proxy port in its config.yaml", None, 0, false, true);
        };
        let (pstate, pdetail, pms) = (self.probe_fn)(port, cfg.probe_timeout_s);
        if pstate != "healthy" {
            return MeasureResult::of(
                UNKNOWN,
                format!("no locally healthy proxy to carry the canary (probe {pstate}: {pdetail})"),
                Some(pms),
                0,
                false,
                pstate == "down",
            );
        }
        if match_family_list(&cfg.canary_skip_families, &row.family) {
            return MeasureResult::of(UNKNOWN, format!("the proxy answers; family {} takes no canary from this pass (proxywatch.canary_skip_families)", row.family), Some(pms), 0, false, false);
        }
        let models = word_map(&cfg.canary_models);
        let model = match_family_map(&models, &row.family)
            .map(str::to_owned)
            .or_else(|| str_at(&row.record, "model").filter(|s| !s.trim().is_empty()).map(str::to_owned))
            .or_else(|| home_model(&row.record));
        let key = model.as_deref().and(cfg_key);
        let (Some(model), Some(key)) = (&model, &key) else {
            let why = if model.is_some() {
                "its config.yaml holds no api key".to_owned()
            } else {
                format!("no model for family {}: no proxywatch.canary_models word, record model or settings.json model", row.family)
            };
            return MeasureResult::of(UNKNOWN, format!("the proxy answers; no canary: {why}"), Some(pms), 0, false, false);
        };
        let (cstate, cdetail, cms) = (self.canary_fn)(port, key, model, cfg.canary_timeout_s, cfg.canary_reply_cap);
        MeasureResult::of(cstate, cdetail, Some(cms), 1, false, false)
    }

    fn measure_all(&self, todo: &[SeatRow], cfg: &PassConfig) -> BTreeMap<String, MeasureResult> {
        if todo.is_empty() {
            return BTreeMap::new();
        }
        let mut out: BTreeMap<String, MeasureResult> = if todo.len() == 1 || cfg.canary_workers <= 1 {
            todo.iter().map(|r| (r.seat.clone(), self.measure(r, cfg))).collect()
        } else {
            let results: Mutex<BTreeMap<String, MeasureResult>> = Mutex::new(BTreeMap::new());
            let cursor = Mutex::new(0usize);
            let worker_n = cfg.canary_workers.min(todo.len());
            thread::scope(|s| {
                for _ in 0..worker_n {
                    s.spawn(|| loop {
                        let idx = {
                            let mut c = cursor.lock().unwrap_or_else(|e| e.into_inner());
                            if *c >= todo.len() {
                                return;
                            }
                            let i = *c;
                            *c += 1;
                            i
                        };
                        let row = &todo[idx];
                        let res = self.measure(row, cfg);
                        results.lock().unwrap_or_else(|e| e.into_inner()).insert(row.seat.clone(), res);
                    });
                }
            });
            results.into_inner().unwrap_or_else(|e| e.into_inner())
        };
        // Lazy `program` (`walk_census`): only resolve seat liveness when at least one non-down seat actually
        // returned probe=`down` or had no proxy port in `config.yaml`. Healthy and `desired_down` seats cost 0 `/proc` walks.
        let need_awake: Vec<String> = out
            .iter()
            .filter(|(_, res)| res.needs_awake)
            .map(|(seat, _)| seat.clone())
            .collect();
        if !need_awake.is_empty() {
            let awake_map: BTreeMap<String, bool> = match &self.program {
                Some(reader) => reader(&need_awake)
                    .into_iter()
                    .map(|(k, v)| (k, matches!(v.as_deref(), Ok("running"))))
                    .collect(),
                None => BTreeMap::new(),
            };
            for seat in need_awake {
                if let Some(res) = out.get_mut(&seat) {
                    res.unprobed = !awake_map.get(&seat).copied().unwrap_or(false);
                }
            }
        }
        out
    }

    /// Execute one full or dark-only pass under `.state/.proxywatch.lock`, updating `.state/proxywatch.json` and `.last-good`.
    #[cfg(test)]
    fn run_pass(&mut self, dark_only: bool, now: f64) -> Result<PassOutcome, String> {
        let s = Settings::load(&self.root)?;
        let cfg = PassConfig::from_settings(&s);
        self.run_pass_with(&s, &cfg, dark_only, now)
    }

    fn run_pass_with(&mut self, s: &Settings, cfg: &PassConfig, dark_only: bool, now: f64) -> Result<PassOutcome, String> {
        let run_lock = Arc::clone(&self.run_lock);
        let _inproc = run_lock.lock().unwrap_or_else(|e| e.into_inner());
        let state_dir = self.root.join(".state");
        std::fs::create_dir_all(&state_dir).map_err(|e| format!("mkdir .state: {e}"))?;
        let lock_path = self.root.join(LOCK_REL);
        let _flock = LockGuard::exclusive_until(
            &lock_path,
            Instant::now() + fleetd_infra::time::safe_duration_secs(cfg.lock_wait_s),
            fleetd_infra::time::safe_duration_secs(cfg.lock_poll_s),
        )
        .map_err(|e| format!("proxywatch lock {}: {e}", lock_path.display()))?;
        let quota_clear = self.quota_clear(s, now, &[]);

        let state_path = self.root.join(STATE_REL);
        let prior = self.read_prior_cached(&state_path, cfg.record_max_bytes)?;
        let only: Option<BTreeSet<String>> = dark_only.then(|| {
            prior.get("upstream").and_then(Value::as_object).into_iter().flatten()
                .filter_map(|(f, r)| {
                    let obj = r.as_object()?;
                    let held = i64_at(obj, "resets_at_ms").is_some_and(|ms| (ms as f64) > now * 1000.0);
                    (is_true(obj, "dark") && !held).then(|| f.clone())
                }).collect()
        });

        let rows = if only.as_ref().is_none_or(|set| !set.is_empty()) { self.census(s, cfg, &prior) } else { Vec::new() };
        let latched = latched_seats(&prior);
        let todo: Vec<SeatRow> = rows.iter()
            .filter(|r| only.as_ref().is_none_or(|set| set.contains(&r.family)) && !latched.contains(&(r.family.clone(), r.seat.clone())))
            .cloned().collect();
        let drift_due = self.drift.due(s, now);
        if dark_only && !drift_due {
            let has_live_todo = todo.iter().any(|r| r.down.is_none());
            let has_dark_family_without_live = only.as_ref().is_some_and(|set| {
                set.iter().any(|fam| {
                    let fam_has_live = rows.iter().any(|r| r.family == *fam && r.down.is_none());
                    !fam_has_live
                        && prior
                            .get("upstream")
                            .and_then(|u| u.get(fam))
                            .and_then(Value::as_object)
                            .is_some_and(|o| {
                                is_true(o, "dark") && str_at(o, "detail") != Some("family absent from current seat census")
                            })
                })
            });
            if !has_live_todo && !has_dark_family_without_live {
                return Ok(PassOutcome { canaries: 0, written: false });
            }
        }

        let measured = self.measure_all(&todo, cfg);
        let hub = hub_fault(&measured, &prior, now, cfg.pass_period_s);
        let upstream = fold_upstream(&rows, &measured, &prior, now, only.as_ref(), hub.as_ref());
        let (runtime, refusals) = build_proofs(&rows, &measured, &prior, now, only.as_ref(), cfg.max_age_s);

        let mut doc = prior;
        let proofs_at = if !dark_only { json!(now) } else { doc.get("proofs_at").cloned().unwrap_or_else(|| json!(now)) };
        doc.extend([
            ("ts".into(), json!(now)),
            ("proofs_at".into(), proofs_at),
            ("upstream".into(), Value::Object(upstream)),
            ("proxy_runtime".into(), Value::Object(runtime)),
            ("canary_refusals".into(), Value::Object(refusals)),
            ("writer".into(), json!("fleetd")),
            ("hub_fault".into(), hub.map_or(Value::Null, Value::Object)),
            ("quota_clear".into(), quota_clear),
        ]);
        if !dark_only {
            let completed = fleetd_infra::time::UtcTimestamp::now().map_or(now, |t| t.as_unix_f64()).max(now);
            doc.insert("completed_at".into(), json!(completed));
            self.last_full = Some(now);
        }
        // The drift rung's sample is this pass's own, stamped by the run that judged it; between its runs the last one stands
        // with its own `ts`, which `fleet proxywatch` judges apart from the record's.
        if drift_due {
            let post = |room: &str, text: &str, key: &str| self.notice_post.as_ref().map_or(Err("no chat is bound".to_owned()), |post| post(room, text, key));
            let sample = self.drift.run(&self.root, s, doc.get(crate::proxydrift::KEY), now, &post, &self.drift_start);
            doc.insert(crate::proxydrift::KEY.into(), sample);
        }
        let carried: Vec<Value> = doc.keys().filter(|k| !PASS_OWNED.contains(&k.as_str())).map(|k| json!(k)).collect();
        doc.insert("carried".into(), Value::Array(carried));

        let bytes = fleetd_infra::json::encode(&Value::Object(doc.clone())).map_err(|e| format!("encode proxywatch.json: {e}"))?;
        let opts = ReplaceOptions { mode: 0o644 };
        replace_atomic(&self.root.join(LAST_GOOD_REL), &bytes, opts).map_err(|e| format!("write proxywatch.json.last-good: {e}"))?;
        replace_atomic(&state_path, &bytes, opts).map_err(|e| format!("write proxywatch.json: {e}"))?;
        self.prior_cache = stat_regular_no_follow(&state_path).ok().flatten().map(|k| (k, doc));

        Ok(PassOutcome { canaries: measured.values().map(|m| m.sent).sum(), written: true })
    }
}

impl Pass {
    /// proxyquota.rs beside the pass: clear each named codex proxy's quota cooldown on an account the vendor's reading says
    /// is allowed, or that `refilled` names, and post one [FYI] row per clear. Answers what it did for the record.
    fn quota_clear(&self, s: &Settings, now: f64, refilled: &[String]) -> Value {
        let call = crate::proxyquota::live(&self.root, s);
        let (cleared, lines) = crate::proxyquota::pass(&self.root, s, now, refilled, call.as_ref());
        if let Some(post) = self.notice_post.as_ref() {
            crate::proxyquota::tell(&cleared, &s.text("proxywatch.outbox_fyi_room"), &|room, text, key| post(room, text, key));
        }
        json!({"at": now, "cleared": cleared.iter().map(|c| json!({"proxy": c.proxy, "auth_index": c.auth_index})).collect::<Vec<_>>(), "lines": lines})
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let cfg = PassConfig::from_settings(&s);
        if !cfg.pass_enabled {
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(cfg.pass_period_s.max(1.0)));
            return Outcome::Unchanged;
        }
        if self.last_full.is_none() {
            if let Ok(prior) = self.read_prior_cached(&self.root.join(STATE_REL), cfg.record_max_bytes) {
                self.last_full = prior_stamp(&prior);
            }
        }
        let due = self.last_full.is_none_or(|lf| now - lf >= cfg.pass_period_s);
        match self.run_pass_with(&s, &cfg, !due, now) {
            Ok(outcome) => {
                let room = s.text("proxywatch.outbox_fyi_room");
                let post = |room: &str, text: &str, key: &str| self.notice_post.as_ref().map_or(Err("no chat is bound".to_owned()), |post| post(room, text, key));
                let push = self.push.as_deref().map(|push| push as &dyn Fn(&str, &str, &str, &str) -> bool);
                let sink = crate::codexautoreset::Sink { room: &room, post: &post, push };
                let rep = crate::codexautoreset::resident_pass(&self.root, &s, now, &crate::codexautoreset::send(), Some(&sink));
                // A spent credit refills the account now: every proxy's cooldown on it goes at once, not at the next reading.
                if let Some(file) = rep.refilled.as_ref() {
                    let _ = self.quota_clear(&s, now, std::slice::from_ref(file));
                }
                ctx.wake_in(self.next_delay(&cfg, now));
                if outcome.written { Outcome::Changed } else { Outcome::Unchanged }
            }
            Err(why) => {
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(cfg.dark_every_s.max(1.0)));
                Outcome::Failed(why)
            }
        }
    }
}

fn read_prior_doc(path: &Path, max_bytes: u64) -> Result<Map<String, Value>, String> {
    let err = |e: &dyn std::fmt::Display| format!("the proxywatch record does not read ({e}); a corrupt record is never an empty latch");
    let raw = match read_no_follow(path, max_bytes, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(err(&e)),
    };
    match fleetd_infra::json::decode::<Value>(&raw).map_err(|e| err(&e))? {
        Value::Object(map) => Ok(map),
        _ => Err("the proxywatch record is not an object".to_owned()),
    }
}

fn latched_seats(prior: &Map<String, Value>) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for (family, rec) in prior.get("upstream").and_then(Value::as_object).into_iter().flatten() {
        for (seat, row) in rec.get("seats").and_then(Value::as_object).into_iter().flatten() {
            if row.get("state").and_then(Value::as_str).is_some_and(is_turn_reading) {
                out.insert((family.clone(), seat.clone()));
            }
        }
    }
    out
}

fn hub_fault(measured: &BTreeMap<String, MeasureResult>, prior: &Map<String, Value>, now: f64, period_s: f64) -> Option<Map<String, Value>> {
    let (seat, got) = measured.iter().find(|(_, g)| g.state == HUB)?;
    let hub = hub_name();
    let since = prior.get("hub_fault").and_then(Value::as_object)
        .filter(|h| str_at(h, "hub") == Some(hub.as_str()) && f64_at(h, "at").is_some_and(|at| (0.0..=period_s).contains(&(now - at))))
        .and_then(|h| str_at(h, "since"))
        .map_or_else(|| walls::epoch_ts(now), str::to_owned);
    let detail = if got.detail.is_empty() { "the hub's own network failed" } else { &got.detail };
    Some(json_obj(json!({"state": HUB, "hub": hub, "seat": seat, "detail": detail, "since": since, "at": now as i64})))
}

fn seat_record(got: &MeasureResult, before: &Map<String, Value>, now: f64) -> Map<String, Value> {
    let reset_expired = i64_at(before, "resets_at_ms").is_some_and(|ms| (ms as f64) <= now * 1000.0);
    let prior_dark = got.unprobed && is_true(before, "dark") && !reset_expired;
    let same = str_at(before, "state") == Some(got.state.as_str());
    let mut rec = json_obj(json!({
        "state": got.state, "detail": got.detail, "ms": got.ms,
        "dark": is_dark_state(&got.state) || prior_dark,
        "since": since_of(before, same || prior_dark, now), "measured_at": now,
    }));
    if got.unprobed { rec.insert("unprobed".into(), Value::Bool(true)); }
    if prior_dark {
        if let Some(lds) = before.get("last_dark_state").or_else(|| before.get("state")) {
            rec.insert("last_dark_state".into(), lds.clone());
        }
        if i64_at(before, "resets_at_ms").is_some() {
            copy_keys(before, &mut rec, &["resets_at_ms", "reset_kind", "reset_source"]);
        }
    }
    if got.state == HEALTHY {
        rec.insert("canary_ok_at_ms".into(), json!((now * 1000.0) as i64));
    } else if let Some(ok_ms) = i64_at(before, "canary_ok_at_ms") {
        rec.insert("canary_ok_at_ms".into(), json!(ok_ms));
    }
    if matches!(got.state.as_str(), QUOTA_WALL | "QUOTA-402") {
        if let Some(at) = first_iso_instant(&got.detail).filter(|&at| at > now) {
            rec.extend([("resets_at_ms".into(), json!((at * 1000.0) as i64)), ("reset_kind".into(), json!("vendor")), ("reset_source".into(), json!("canary"))]);
        }
    }
    rec
}

fn family_record(seats: BTreeMap<String, Map<String, Value>>, before: &Map<String, Value>, now: f64) -> Map<String, Value> {
    let is_unprobed_unk = |r: &Map<String, Value>| is_true(r, "unprobed") && str_at(r, "state") == Some(UNKNOWN);
    let (state, dark, selected) = {
        let probed: BTreeMap<&String, &Map<String, Value>> = seats.iter().filter(|(_, r)| !is_unprobed_unk(r)).collect();
        let measured = if !probed.is_empty() && probed.values().all(|r| is_true(r, "dark")) {
            probed
        } else {
            let mut m = probed;
            m.extend(seats.iter().filter(|(_, r)| is_unprobed_unk(r) && is_true(r, "dark")));
            if m.is_empty() { seats.iter().collect() } else { m }
        };
        let non_turn: BTreeMap<&String, &Map<String, Value>> = measured.iter()
            .filter(|(_, r)| !is_turn_reading(str_at(r, "state").unwrap_or("")))
            .map(|(k, v)| (*k, *v)).collect();
        let composing = if non_turn.is_empty() { measured } else { non_turn };
        let states: BTreeSet<&str> = composing.values().map(|r| str_at(r, "state").unwrap_or(UNKNOWN)).collect();
        let dark = !composing.is_empty() && composing.values().all(|r| is_true(r, "dark"));
        let state = if states.contains(UNKNOWN) { UNKNOWN }
            else if states.len() == 1 { *states.iter().next().unwrap_or(&UNKNOWN) }
            else if states.iter().all(|s| is_turn_reading(s)) { "TURN-DEGRADED" }
            else if dark { "FAMILY-MIXED" }
            else { UNKNOWN };
        let selected = composing.iter()
            .min_by_key(|(n, r)| (str_at(r, "state") == Some(HEALTHY), n.as_str()))
            .map(|(n, _)| (*n).clone());
        (state.to_owned(), dark, selected)
    };
    let timings: Vec<i64> = seats.values().filter_map(|r| i64_at(r, "ms")).collect();
    let total_ms = (!timings.is_empty()).then(|| timings.into_iter().sum::<i64>());
    let same = str_at(before, "state") == Some(state.as_str());
    let detail = seats.iter()
        .map(|(n, r)| format!("{n}={} ({})", str_at(r, "state").unwrap_or(UNKNOWN), str_at(r, "detail").unwrap_or("")))
        .collect::<Vec<_>>().join("; ");
    let members: Map<String, Value> = seats.iter()
        .map(|(n, r)| (n.clone(), r.get("state").cloned().unwrap_or_else(|| json!(UNKNOWN)))).collect();
    let first_reset = matches!(state.as_str(), QUOTA_WALL | "QUOTA-402").then(|| {
        seats.values().filter(|r| i64_at(r, "resets_at_ms").is_some())
            .min_by_key(|r| i64_at(r, "resets_at_ms").unwrap_or(i64::MAX)).cloned()
    }).flatten();
    let seats_json: Map<String, Value> = seats.into_iter().map(|(n, r)| (n, Value::Object(r))).collect();
    let mut out = json_obj(json!({
        "state": state, "detail": detail, "ms": total_ms, "seat": selected,
        "seats": seats_json, "members": members, "since": since_of(before, same, now), "dark": dark,
    }));
    if same { copy_keys(before, &mut out, &["transition_id", "last_dark_state"]); }
    if let Some(first) = &first_reset {
        copy_keys(first, &mut out, &["resets_at_ms", "reset_kind", "reset_source"]);
    }
    out
}

fn hub_family(rows: &[&SeatRow], before_fam: &Map<String, Value>, now: f64, fault: &Map<String, Value>) -> Map<String, Value> {
    let before_seats = before_fam.get("seats").and_then(Value::as_object);
    let fault_detail = str_at(fault, "detail").unwrap_or("hub transport error");
    let mut seats = Map::new();
    for row in rows {
        let before = before_seats.and_then(|m| m.get(&row.seat)).and_then(Value::as_object).cloned().unwrap_or_default();
        let entry = if let Some(reason) = &row.down {
            down_seat(reason, since_of(&before, str_at(&before, "state") == Some(DOWN), now))
        } else if str_at(&before, "state").is_some_and(is_turn_reading) {
            Value::Object(carry_turn_latch(before))
        } else {
            json!({"state": UNKNOWN, "detail": fault_detail, "ms": null, "dark": false,
                   "since": since_of(&before, str_at(&before, "state") == Some(UNKNOWN), now), "measured_at": now})
        };
        seats.insert(row.seat.clone(), entry);
    }
    let dark = is_true(before_fam, "dark");
    let same = str_at(before_fam, "state") == Some(UNKNOWN) || dark;
    let members: Map<String, Value> = seats.iter()
        .map(|(n, v)| (n.clone(), v.get("state").cloned().unwrap_or_else(|| json!(UNKNOWN)))).collect();
    let mut out = json_obj(json!({
        "state": UNKNOWN, "detail": fault_detail, "ms": null, "seat": null,
        "seats": seats, "members": members, "since": since_of(before_fam, same, now), "dark": dark,
    }));
    if dark { copy_keys(before_fam, &mut out, &["transition_id", "last_dark_state"]); }
    out
}

fn fold_upstream(
    rows: &[SeatRow],
    measured: &BTreeMap<String, MeasureResult>,
    prior: &Map<String, Value>,
    now: f64,
    only: Option<&BTreeSet<String>>,
    hub: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let prior_up = prior.get("upstream").and_then(Value::as_object);
    let mut grouped: BTreeMap<String, Vec<&SeatRow>> = BTreeMap::new();
    for row in rows { grouped.entry(row.family.clone()).or_default().push(row); }
    let mut all_fams: BTreeSet<String> = grouped.keys().cloned().collect();
    if let Some(pu) = prior_up { all_fams.extend(pu.keys().cloned()); }
    let mut out = Map::new();
    for family in all_fams {
        let before_fam = prior_up.and_then(|m| m.get(&family)).and_then(Value::as_object).cloned().unwrap_or_default();
        if only.is_some_and(|s| !s.contains(&family)) {
            if !before_fam.is_empty() { out.insert(family, Value::Object(before_fam)); }
            continue;
        }
        let before_seats = before_fam.get("seats").and_then(Value::as_object);
        if let Some(fault) = hub {
            if let Some(frows) = grouped.get(&family).filter(|r| r.iter().any(|x| x.down.is_none())) {
                out.insert(family, Value::Object(hub_family(frows, &before_fam, now, fault)));
                continue;
            }
        }
        let Some(frows) = grouped.get(&family) else {
            if is_true(&before_fam, "dark") {
                out.insert(family, json!({"state": UNKNOWN, "detail": "family absent from current seat census", "ms": null, "seat": null, "seats": {}, "members": {}, "since": before_fam.get("since").cloned().unwrap_or(Value::Null), "dark": true}));
            }
            continue;
        };
        let live: Vec<&SeatRow> = frows.iter().copied().filter(|r| r.down.is_none()).collect();
        if live.is_empty() {
            let (mut seats, mut members) = (Map::new(), Map::new());
            for r in frows {
                let since = before_seats.and_then(|m| m.get(&r.seat)).and_then(Value::as_object)
                    .map_or_else(|| walls::epoch_ts(now), |b| since_of(b, str_at(b, "state") == Some(DOWN), now));
                seats.insert(r.seat.clone(), down_seat(r.down.as_deref().unwrap_or("desired-down"), since));
                members.insert(r.seat.clone(), json!(DOWN));
            }
            let same = str_at(&before_fam, "state") == Some(DOWN);
            let mut down_fam = json_obj(json!({"state": DOWN, "seats": seats, "members": members, "dark": false, "since": since_of(&before_fam, same, now)}));
            if same { copy_keys(&before_fam, &mut down_fam, &["transition_id"]); }
            out.insert(family, Value::Object(down_fam));
            continue;
        }
        let mut seats = BTreeMap::new();
        for row in live {
            let before = before_seats.and_then(|m| m.get(&row.seat)).and_then(Value::as_object).cloned().unwrap_or_default();
            if str_at(&before, "state").is_some_and(is_turn_reading) {
                seats.insert(row.seat.clone(), carry_turn_latch(before));
            } else if let Some(got) = measured.get(&row.seat) {
                seats.insert(row.seat.clone(), seat_record(got, &before, now));
            }
        }
        out.insert(family, Value::Object(family_record(seats, &before_fam, now)));
    }
    out
}

fn build_proofs(
    rows: &[SeatRow],
    measured: &BTreeMap<String, MeasureResult>,
    prior: &Map<String, Value>,
    now: f64,
    only: Option<&BTreeSet<String>>,
    max_age_s: f64,
) -> (Map<String, Value>, Map<String, Value>) {
    let runtime: Map<String, Value> = prior.get("proxy_runtime").and_then(Value::as_object).into_iter().flatten()
        .filter(|(_, proof)| proof.get("observed_at").and_then(Value::as_f64).is_some_and(|seen| (0.0..=max_age_s).contains(&(now - seen))))
        .map(|(seat, proof)| (seat.clone(), proof.clone())).collect();
    let old_ref = prior.get("canary_refusals").and_then(Value::as_object);
    let mut refusals = Map::new();
    for row in rows {
        if runtime.contains_key(&row.seat) { continue; }
        if only.is_some_and(|s| !s.contains(&row.family)) {
            if let Some(prev) = old_ref.and_then(|m| m.get(&row.seat)) { refusals.insert(row.seat.clone(), prev.clone()); }
            continue;
        }
        let msg = match measured.get(&row.seat) {
            Some(got) if matches!(got.state.as_str(), DOWN | UNKNOWN) => format!("runtime unmeasured: {}", got.detail),
            Some(got) => format!("runtime unmeasured: fleet 0.1's pass does not build the runtime proof yet; its canary read {}", got.state),
            None => "runtime unmeasured: fleet 0.1's pass does not build the runtime proof yet; its canary read a carried real-turn latch, not canaried".into(),
        };
        refusals.insert(row.seat.clone(), Value::String(msg));
    }
    (runtime, refusals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-pw-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    /// A loopback stand-in for a codex proxy's management routes: answers `GET /v0/management/auth-files` with `files` and
    /// `POST /v0/management/reset-quota` with 200, and records each request's line, management key and body.
    type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

    fn management_proxy(files: Value) -> (u16, Seen) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming().take(16) {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let (head, body) = loop {
                    let Ok(n) = stream.read(&mut buf) else { break (String::new(), String::new()) };
                    if n == 0 { break (String::new(), String::new()) }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..at]).into_owned();
                        let want: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                        while raw.len() < at + 4 + want {
                            match stream.read(&mut buf) { Ok(0) | Err(_) => break, Ok(n) => raw.extend_from_slice(&buf[..n]) }
                        }
                        break (head, String::from_utf8_lossy(&raw[at + 4..]).into_owned());
                    }
                };
                let line = head.lines().next().unwrap_or_default().to_owned();
                let key = head.lines().find_map(|l| l.strip_prefix("X-Management-Key: ")).unwrap_or_default().to_owned();
                let answer = if line.starts_with("GET /v0/management/auth-files") { files.to_string() } else { r#"{"status":"ok"}"#.to_owned() };
                log.lock().unwrap().push((line, key, body));
                let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len()).as_bytes());
            }
        });
        (port, seen)
    }

    /// One codex proxy instance under seats/codex/instances, its management secret, and the budget pass's reading of one
    /// account whose 7d window reads `week_used`.
    fn quota_fixture(tag: &str, port: u16, now: f64, week_used: f64) -> PathBuf {
        let root = tmp_root(tag);
        let dir = root.join("seats/codex/instances/alpha-codex");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), format!("port: {port}\n")).unwrap();
        std::fs::write(dir.join("mgmt.token"), "fixture-mgmt-secret\n").unwrap();
        let (state, allowed) = if week_used >= 100.0 { ("exhausted", false) } else { ("ok", true) };
        std::fs::write(root.join(".state/codex-pool-budget.json"), serde_json::to_vec(&json!({
            "ts": now - 60.0, "member_plans": {"member-alpha": "pro"},
            "rows": [{"file": "codex-alpha.json", "state": state, "allowed": allowed, "windows": [{"label": "7d", "used_percent": week_used}]}],
        })).unwrap()).unwrap();
        root
    }

    fn held_alpha() -> Value {
        json!({"files": [
            {"name": "codex-alpha.json", "auth_index": "idx-alpha", "unavailable": true, "status": "error", "status_message": "quota",
             "next_retry_after": "2027-01-20T00:00:00Z", "updated_at": "2027-01-01T00:00:00Z"},
            {"name": "codex-beta.json", "auth_index": "idx-beta", "unavailable": false},
        ]})
    }

    fn resets(seen: &Mutex<Vec<(String, String, String)>>) -> Vec<(String, String, String)> {
        seen.lock().unwrap().iter().filter(|r| r.0.starts_with("POST /v0/management/reset-quota")).cloned().collect()
    }

    /// The vendor's reading says the account is allowed after the hold began, so the pass asks the proxy to reset that
    /// one auth, by its index, with the proxy's own management key.
    #[test]
    fn an_allowed_account_a_proxy_still_holds_gets_one_reset_quota_by_its_auth_index() {
        let now = 1_800_000_000.0;
        let (port, seen) = management_proxy(held_alpha());
        let root = quota_fixture("quota-allowed", port, now, 0.0);
        let mut pass = Pass::new(&root, None);
        pass.run_pass(false, now).unwrap();
        let got = resets(&seen);
        assert_eq!(got.len(), 1, "exactly one reset-quota call: {:?}", seen.lock().unwrap());
        assert_eq!(got[0].2, r#"{"auth_index":"idx-alpha"}"#);
        assert_eq!(got[0].1, "fixture-mgmt-secret", "the proxy's own management key");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An account the reading still shows at 100% of its week stays held: no reset-quota call.
    #[test]
    fn an_account_still_at_its_weekly_wall_gets_no_reset_quota() {
        let now = 1_800_000_000.0;
        let (port, seen) = management_proxy(held_alpha());
        let root = quota_fixture("quota-walled", port, now, 100.0);
        let mut pass = Pass::new(&root, None);
        pass.run_pass(false, now).unwrap();
        assert!(resets(&seen).is_empty(), "{:?}", seen.lock().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_and_transport_error_match_prior() {
        assert_eq!(classify(402, "insufficient credit", None), QUOTA_WALL);
        assert_eq!(classify(429, "Weekly Limit Exhausted", None), QUOTA_WALL);
        assert_eq!(classify(429, "too many requests per minute", None), RATE_LIMITED);
        assert_eq!(classify(403, "local refusal", Some("local")), "PROXY-LOCAL-403");
        assert_eq!(classify(429, "5 cooling down (reset in 2h) last error: Weekly Limit Exhausted", Some("local")), QUOTA_WALL);
        assert_eq!(classify(429, "all accounts cooling down", Some("local")), PROXY_COOLDOWN);
        assert!(transport_error("Post https://api: dial tcp 1.2.3.4:443: network is unreachable").is_some());
        assert!(transport_error("lookup api.example.com on 127.0.0.53:53: no such host").is_some());
        let (st, det) = answer_state(200, b"dial tcp: i/o timeout", None);
        assert_eq!(st, HUB);
        assert!(det.contains("hub's own transport failure"));
    }

    #[test]
    fn corrupt_or_symlinked_proxywatch_fails_closed() {
        let root = tmp_root("failclosed");
        std::fs::write(root.join(STATE_REL), b"{not-json").unwrap();
        let mut pass = Pass::new(&root, None);
        let err = pass.run_pass(false, 1_800_000_000.0).unwrap_err();
        assert!(err.contains("corrupt record is never an empty latch"), "{err}");

        let target = root.join("elsewhere.json");
        std::fs::write(&target, b"{}").unwrap();
        std::fs::remove_file(root.join(STATE_REL)).unwrap();
        symlink(&target, root.join(STATE_REL)).unwrap();
        let err = pass.run_pass(false, 1_800_000_000.0).unwrap_err();
        assert!(err.contains("does not read"), "symlink must fail closed: {err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dark_only_skips_when_healthy_and_rechecks_only_dark_unheld() {
        let root = tmp_root("darkonly");
        let dir = root.join("seats/codex/instances/s1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), "port: 19999\napi-keys:\n  - \"k1\"\n").unwrap();
        std::fs::write(
            root.join("seats/s1.json"),
            serde_json::to_vec(&json!({"harness": "claude-proxy", "family": "codex", "model": "gpt-6.2-sol", "proxy_dir": dir})).unwrap(),
        )
        .unwrap();
        let now = 1_800_000_000.0;
        let mut pass = Pass::new(&root, None).with_probes(
            Arc::new(|_, _| ("healthy".into(), "HTTP 401".into(), 2)),
            Arc::new(|_, _, _, _, _| (HEALTHY.into(), "HTTP 200 ok".into(), 5)),
        );
        let full = pass.run_pass(false, now).unwrap();
        assert!(full.written && full.canaries == 1);
        // All families healthy -> dark_only writes nothing and sends 0 canaries.
        let skip = pass.run_pass(true, now + 60.0).unwrap();
        assert!(!skip.written && skip.canaries == 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unprobed_asleep_sibling_does_not_poison_awake_healthy_family_unless_prior_dark() {
        let root = tmp_root("siblings");
        let d1 = root.join("seats/codex/instances/s1");
        let d2 = root.join("seats/codex/instances/s2");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        std::fs::write(d1.join("config.yaml"), "port: 19001\napi-keys:\n  - \"k1\"\n").unwrap();
        std::fs::write(d2.join("config.yaml"), "port: 19002\napi-keys:\n  - \"k2\"\n").unwrap();
        std::fs::write(root.join("seats/s1.json"), serde_json::to_vec(&json!({"harness": "claude-proxy", "family": "codex", "model": "gpt-6.2-sol", "proxy_dir": d1})).unwrap()).unwrap();
        std::fs::write(root.join("seats/s2.json"), serde_json::to_vec(&json!({"harness": "claude-proxy", "family": "codex", "model": "gpt-6.2-sol", "proxy_dir": d2})).unwrap()).unwrap();
        let prog: LiveReader = Arc::new(|names| {
            names.iter().map(|n| (n.clone(), Ok(if n == "s1" { "running" } else { "gone" }.to_owned()))).collect()
        });
        let mut pass = Pass::new(&root, Some(prog)).with_probes(
            Arc::new(|port, _| if port == 19001 { ("healthy".into(), "HTTP 401".into(), 2) } else { ("down".into(), "conn refused".into(), 1) }),
            Arc::new(|_, _, _, _, _| (HEALTHY.into(), "HTTP 200 ok".into(), 5)),
        );
        pass.run_pass(false, 1_800_000_000.0).unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(root.join(STATE_REL)).unwrap()).unwrap();
        assert_eq!(doc["upstream"]["codex"]["state"], HEALTHY, "{doc}");
        assert_eq!(doc["upstream"]["codex"]["seats"]["s2"]["unprobed"], true, "{doc}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_network_fault_judges_no_family_and_carries_turn_latch() {
        let root = tmp_root("hubfault");
        let dir = root.join("seats/codex/instances/s1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), "port: 19003\napi-keys:\n  - \"k1\"\n").unwrap();
        std::fs::write(root.join("seats/s1.json"), serde_json::to_vec(&json!({"harness": "claude-proxy", "family": "codex", "model": "gpt-6.2-sol", "proxy_dir": dir})).unwrap()).unwrap();
        std::fs::write(
            root.join(STATE_REL),
            serde_json::to_vec(&json!({
                "ts": 1_799_999_000.0,
                "upstream": {"codex": {"state": "QUOTA-WALL", "dark": true, "since": "2026-12-06T00:00:00Z", "seats": {}}}
            }))
            .unwrap(),
        )
        .unwrap();
        let mut pass = Pass::new(&root, None).with_probes(
            Arc::new(|_, _| ("healthy".into(), "HTTP 401".into(), 1)),
            Arc::new(|_, _, _, _, _| (HUB.into(), "HTTP 502: hub dial tcp failed".into(), 1)),
        );
        pass.run_pass(false, 1_800_000_000.0).unwrap();
        let doc: Value = serde_json::from_slice(&std::fs::read(root.join(STATE_REL)).unwrap()).unwrap();
        assert_eq!(doc["hub_fault"]["state"], HUB, "{doc}");
        assert_eq!(doc["upstream"]["codex"]["state"], UNKNOWN, "{doc}");
        assert_eq!(doc["upstream"]["codex"]["dark"], true, "prior darkness carried on hub fault: {doc}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Gate 1/2 RED-first: live hub `glm53` family is dark `TURN-STARVED` (`fleet-glm53` latched) alongside a
    /// `desired_down` seat (`glm53`). Every 60 s `dark_only` tick re-read all ~252 seat JSONs, invoked `program`
    /// (`SeatsDuty::programs` -> full `/proc` walk ~2.7 MB + 50 ms CPU!) for the `desired_down` seat that ignores
    /// `awake`, and atomically rewrote `proxywatch.json` + `.last-good` with zero change.
    #[test]
    fn dark_only_with_latched_live_and_desired_down_skips_program_census_and_file_rereads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = tmp_root("dark-rchar");
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();

        // Populate 120 realistic (~2.5 KB) seat JSON files across both seat dirs.
        let pad = "p".repeat(2200);
        for i in 0..60 {
            let rec = json!({"harness": "claude-native", "family": "claude", "pad": pad});
            std::fs::write(root.join(format!("seats/native-{i:03}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
            std::fs::write(root.join(format!("fleetd-front/seats/current-{i:03}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        let d_codex = root.join("seats/codex/instances/s1");
        std::fs::create_dir_all(&d_codex).unwrap();
        std::fs::write(d_codex.join("config.yaml"), "port: 19011\napi-keys:\n  - \"k1\"\n").unwrap();
        std::fs::write(
            root.join("fleetd-front/seats/s1.json"),
            serde_json::to_vec(&json!({"harness": "claude-proxy", "family": "codex", "model": "gpt-6.2-sol", "proxy_dir": d_codex})).unwrap(),
        )
        .unwrap();

        // Dark family `glm53`: one live TURN-STARVED seat (`fleet-glm53`) + one desired_down seat (`glm53`).
        let d_glm = root.join("seats/glm53/instances/fleet-glm53");
        let d_glm_down = root.join("seats/glm53");
        std::fs::create_dir_all(&d_glm).unwrap();
        std::fs::write(d_glm.join("config.yaml"), "port: 19012\napi-keys:\n  - \"k2\"\n").unwrap();
        std::fs::write(d_glm_down.join("config.yaml"), "port: 19013\napi-keys:\n  - \"k3\"\n").unwrap();
        std::fs::write(
            root.join("fleetd-front/seats/fleet-glm53.json"),
            serde_json::to_vec(&json!({"harness": "claude-proxy", "family": "glm53", "model": "glm-5.3", "proxy_dir": d_glm})).unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("fleetd-front/seats/glm53.json"),
            serde_json::to_vec(&json!({
                "harness": "claude-proxy",
                "family": "glm53",
                "proxy_dir": d_glm_down,
                "desired_down": {"at": "2026-11-18T06:54:08Z", "by": "test-operator", "reason": null}
            }))
            .unwrap(),
        )
        .unwrap();

        // Seed proxywatch.json with glm53 TURN-STARVED (dark: true) matching live hub.
        let now = 1_800_000_000.0;
        std::fs::write(
            root.join(STATE_REL),
            serde_json::to_vec(&json!({
                "ts": now - 100.0,
                "proofs_at": now - 100.0,
                "upstream": {
                    "glm53": {
                        "state": "TURN-STARVED",
                        "dark": true,
                        "since": "2026-11-18T06:20:12Z",
                        "seats": {
                            "fleet-glm53": {"state": "TURN-STARVED", "dark": true, "since": "2026-10-30T01:35:32Z"}
                        }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let prog_calls = Arc::new(AtomicUsize::new(0));
        let pc = Arc::clone(&prog_calls);
        let prog: LiveReader = Arc::new(move |names| {
            pc.fetch_add(1, Ordering::SeqCst);
            names.iter().map(|n| (n.clone(), Ok("running".to_owned()))).collect()
        });
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let prc = Arc::clone(&probe_calls);
        let mut pass = Pass::new(&root, Some(prog)).with_probes(
            Arc::new(move |_, _| {
                prc.fetch_add(1, Ordering::SeqCst);
                ("healthy".into(), "HTTP 401".into(), 1)
            }),
            Arc::new(|_, _, _, _, _| (HEALTHY.into(), "HTTP 200 ok".into(), 2)),
        );

        // Full pass: s1 is healthy, fleet-glm53 is latched, glm53 is desired_down.
        // Because NO live seat returned probe=down or missing port, `program` (walk_census) must NOT be called!
        let full = pass.run_pass(false, now).unwrap();
        assert!(full.written && full.canaries == 1);
        assert_eq!(
            prog_calls.load(Ordering::SeqCst),
            0,
            "full pass with all healthy/latched/desired-down seats must not call program walk_census"
        );

        // 10 steady-state 60s dark_only passes: must call program 0 times, write 0 times, read < 128 KiB total!
        let t0 = Instant::now();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let mut writes = 0usize;
        for k in 1..=10 {
            let out = pass.run_pass(true, now + (k as f64) * 60.0).unwrap();
            if out.written {
                writes += 1;
            }
        }
        let dark_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!(
            "[METRIC proxywatch_dark_only_10x] rchar={dark_rchar} bytes ({:.1} KiB/pass), wall={:.2} ms, prog_calls={}, writes={writes}",
            dark_rchar as f64 / 10.0 / 1024.0,
            t0.elapsed().as_secs_f64() * 1000.0,
            prog_calls.load(Ordering::SeqCst),
        );
        assert_eq!(
            prog_calls.load(Ordering::SeqCst),
            0,
            "dark_only with only latched + desired_down seats must call program 0 times"
        );
        // The drift rung's sample is the one write these passes owe: once per proxydrift.every_s (300 s), twice in 600 s.
        assert!(
            writes <= 2,
            "dark_only with only latched + desired_down seats must not rewrite proxywatch.json every 60s: {writes} writes"
        );
        assert!(
            dark_rchar < 128 * 1024,
            "10 steady-state dark_only passes read {dark_rchar} bytes (expected < 128 KiB; uncached 120 seat files is > 3 MiB)"
        );

        // Positive control: un-downing `glm53` (removing desired_down) IS seen by next dark_only pass, which probes and writes!
        std::fs::write(
            root.join("fleetd-front/seats/glm53.json"),
            serde_json::to_vec(&json!({
                "harness": "claude-proxy",
                "family": "glm53",
                "model": "glm-5.3",
                "proxy_dir": d_glm_down
            }))
            .unwrap(),
        )
        .unwrap();
        let before_probes = probe_calls.load(Ordering::SeqCst);
        let recovered = pass.run_pass(true, now + 660.0).unwrap();
        assert!(recovered.written && recovered.canaries == 1, "un-downed seat in dark family must be probed and written");
        assert_eq!(probe_calls.load(Ordering::SeqCst), before_probes + 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn decode_chunked_handles_usize_max_chunk_without_panicking() {
        let got = decode_chunked(b"ffffffffffffffff\r\nhello\r\n0\r\n\r\n");
        assert_eq!(got, b"hello\r\n0\r\n\r\n");
        assert_eq!(decode_chunked(b"5\r\nhello\r\n0\r\n\r\n"), b"hello");
    }

    #[test]
    fn http_post_loopback_clamps_extreme_timeout_without_panicking() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        for bad in [1e30, f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            assert!(http_post_loopback(port, "/v1/messages", &[], b"{}", bad).is_err());
        }
    }

    #[test]
    fn http_post_loopback_rejects_crlf_injection_in_path_and_headers() {
        let probe_with = |path: &str, headers: &[(&str, &str)]| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                }
            });
            let res = http_post_loopback(addr.port(), path, headers, b"{}", 1.0);
            if res.is_err() {
                let _ = TcpStream::connect(addr);
            }
            handle.join().unwrap();
            res
        };
        assert!(probe_with("/v1/messages HTTP/1.1\r\nX-Injected: 1", &[]).is_err());
        assert!(probe_with("/v1/messages\nX-Injected: 1", &[]).is_err());
        assert!(probe_with("/v1/messages", &[("Authorization", "Bearer tok\r\nX-Injected: 1")]).is_err());
        assert!(probe_with("/v1/messages", &[("X-Bad\r\nName", "val")]).is_err());
    }

    #[test]
    fn empty_canary_models_watches_all_proxy_families_and_non_empty_restricts() {
        let root = std::env::temp_dir().join(format!("g5-proxywatch-empty-canary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
        let make_seat = |seat: &str, family: &str, model: &str, port: u16| {
            let dir = root.join("seats").join(seat);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("config.yaml"), format!("port: {port}\napi-keys:\n  - \"k-{seat}\"\n")).unwrap();
            std::fs::write(
                root.join(format!("fleetd-front/seats/{seat}.json")),
                serde_json::to_vec(&json!({
                    "harness": "claude-proxy",
                    "family": family,
                    "model": model,
                    "proxy_dir": dir,
                }))
                .unwrap(),
            )
            .unwrap();
        };
        make_seat("alpha-seat", "alpha", "alpha-model", 18101);
        make_seat("beta-seat", "beta", "beta-model", 18102);
        make_seat("skip-seat", "cursor", "cursor-model", 18103);

        // Arm 1: empty proxywatch.canary_models watches every registered claude-proxy family
        // (and still honors canary_skip_families by skipping only the canary on cursor).
        std::fs::write(root.join("settings.json"), json!({"proxywatch.canary_models": []}).to_string()).unwrap();
        let seen_canaries = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = Arc::clone(&seen_canaries);
        let mut pass = Pass::new(&root, None).with_probes(
            Arc::new(|_, _| ("healthy".into(), "HTTP 401".into(), 1)),
            Arc::new(move |_, _, model, _, _| {
                seen_c.lock().unwrap().push(model.to_owned());
                (HEALTHY.into(), "HTTP 200 ok".into(), 2)
            }),
        );
        let out = pass.run_pass(false, 1_796_000_000.0).unwrap();
        assert!(out.written);
        let mut canaried = seen_canaries.lock().unwrap().clone();
        canaried.sort();
        assert_eq!(canaried, vec!["alpha-model", "beta-model"], "empty canary_models must watch all non-skipped proxy families");
        let rec: Value = serde_json::from_slice(&std::fs::read(root.join(".state/proxywatch.json")).unwrap()).unwrap();
        assert!(rec["upstream"].get("alpha").is_some());
        assert!(rec["upstream"].get("beta").is_some());
        assert!(rec["upstream"].get("cursor").is_some());

        // Arm 2: non-empty proxywatch.canary_models restricts strictly to the named families (plus canary_skip_families).
        let _ = std::fs::remove_file(root.join(".state/proxywatch.json"));
        std::fs::write(
            root.join("settings.json"),
            json!({"proxywatch.canary_models": ["alpha=alpha-override"]}).to_string(),
        )
        .unwrap();
        let seen2 = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2_c = Arc::clone(&seen2);
        let mut pass2 = Pass::new(&root, None).with_probes(
            Arc::new(|_, _| ("healthy".into(), "HTTP 401".into(), 1)),
            Arc::new(move |_, _, model, _, _| {
                seen2_c.lock().unwrap().push(model.to_owned());
                (HEALTHY.into(), "HTTP 200 ok".into(), 2)
            }),
        );
        let out2 = pass2.run_pass(false, 1_796_000_000.0).unwrap();
        assert!(out2.written);
        assert_eq!(seen2.lock().unwrap().as_slice(), &["alpha-override"]);
        let rec2: Value = serde_json::from_slice(&std::fs::read(root.join(".state/proxywatch.json")).unwrap()).unwrap();
        assert!(rec2["upstream"].get("alpha").is_some());
        assert!(rec2["upstream"].get("beta").is_none(), "non-empty canary_models must exclude unlisted families");

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
#[path = "proxywatch_drift_tests.rs"]
mod drift_tests;
