//! Model calls go over plain HTTP/1.1 to
//! `http://<superfan.router_host>:<superfan.router_port>/v1/messages` with no redirect following and
//! optional `x-api-key` resolved from `superfan.router_key_ref` (vault) or `superfan.router_key_seat`
//! (seat proxy `config.yaml`).

use crate::secrets_notify::fleet_settings;
use fleetd_infra::child::capped;
use fleetd_infra::fs::read_regular;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const SETTING_KEYS: [&str; 9] = [
    "superfan.model",
    "superfan.provider",
    "superfan.router_host",
    "superfan.router_port",
    "superfan.router_key_ref",
    "superfan.router_key_seat",
    "superfan.answer_budget",
    "superfan.reader_think",
    "superfan.model_timeout_s",
];

const ANSWER_BYTES: usize = 262_144;

#[derive(Clone, Debug)]
struct Settings {
    values: BTreeMap<String, Value>,
}

impl Settings {
    fn load(global: &Path) -> Self {
        let raw = fleet_settings(global, &SETTING_KEYS);
        let mut values = BTreeMap::new();
        for (k, v) in SETTING_KEYS.iter().zip(raw) {
            if let Some(val) = v {
                values.insert((*k).to_string(), val);
            }
        }
        Self { values }
    }

    fn str(&self, key: &str) -> String {
        self.values
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_text(key))
    }

    fn i64(&self, key: &str) -> i64 {
        self.values
            .get(key)
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_i64(key))
    }
}

// ------------------------------------------------------------------ router HTTP

fn parse_proxy_key(config_yaml: &str) -> Option<String> {
    let mut inside = false;
    for line in config_yaml.lines() {
        let stripped = line.trim();
        if stripped == "api-keys:" {
            inside = true;
        } else if inside && !stripped.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
            return None;
        } else if inside {
            if let Some(rest) = stripped.strip_prefix("- ") {
                let key = rest.trim().trim_matches('"').trim_matches('\'');
                if !key.is_empty() {
                    return Some(key.to_string());
                }
            }
        }
    }
    None
}

/// The record of the seat `superfan.router_key_seat` names.
fn key_seat_record(state_root: &Path, seat: &str) -> Result<Map<String, Value>, String> {
    if seat.starts_with('.') || seat.contains(['/', '\\', '\0']) || seat.contains("..") {
        return Err(format!("router key seat {seat:?} is invalid"));
    }
    match read_regular(&state_root.join("seats").join(format!("{seat}.json"))).map(|b| serde_json::from_slice::<Value>(&b)) {
        Ok(Ok(Value::Object(rec))) => Ok(rec),
        _ => Err(format!("router key seat {seat:?} names no seat record")),
    }
}

/// Whose proxy should listen where the judge is called: the seat whose client key the call carries, and the port its own
/// proxy config names (fleetd-seats `proxy::proxy_port`, the reader a seat's start probes with) when that is another one.
fn who_should_listen(state_root: &Path, st: &Settings, port: u16) -> String {
    let seat = st.str("superfan.router_key_seat");
    if seat.is_empty() {
        return "superfan.router_key_seat names no seat whose proxy should listen there".into();
    }
    match key_seat_record(state_root, &seat).map(|rec| fleetd_seats::proxy::proxy_port(&rec)) {
        Err(why) => why,
        Ok(Some(other)) if other != i64::from(port) => {
            format!("superfan.router_key_seat names seat {seat}, but its config.yaml names port {other}, not {port}")
        }
        Ok(_) => format!("the proxy of seat {seat} should listen there"),
    }
}

fn resolve_router_key(global: &Path, state_root: &Path, st: &Settings, notes: &mut Vec<String>) -> Option<String> {
    let key_ref = st.str("superfan.router_key_ref");
    if !key_ref.is_empty() {
        return match crate::secrets_cli::read_secret(global, state_root, &key_ref) {
            Ok(secret) => Some(secret),
            Err(code) => {
                notes.push(format!("router key ref {key_ref:?} did not read: {code}"));
                None
            }
        };
    }
    let seat = st.str("superfan.router_key_seat");
    if seat.is_empty() {
        return None;
    }
    let rec = match key_seat_record(state_root, &seat) {
        Ok(rec) => rec,
        Err(why) => {
            notes.push(why);
            return None;
        }
    };
    let where_dir = rec
        .get("proxy_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| rec.get("directory").and_then(Value::as_str).filter(|s| !s.is_empty()));
    let Some(where_dir) = where_dir.filter(|d| Path::new(d).is_dir()) else {
        notes.push(format!(
            "router key seat {seat:?} names no existing directory ({where_dir:?}): its config.yaml cannot be read"
        ));
        return None;
    };
    let cfg_path = Path::new(where_dir).join("config.yaml");
    let cfg_bytes = match read_regular(&cfg_path) {
        Ok(b) => b,
        Err(_) => {
            notes.push(format!("router key seat {seat:?}: {where_dir}/config.yaml holds no api-keys entry"));
            return None;
        }
    };
    let key = parse_proxy_key(&String::from_utf8_lossy(&cfg_bytes));
    if key.is_none() {
        notes.push(format!("router key seat {seat:?}: {where_dir}/config.yaml holds no api-keys entry"));
    }
    key
}

fn decode_chunked(mut src: &[u8], cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while !src.is_empty() && out.len() < cap {
        let Some(pos) = src.windows(2).position(|w| w == b"\r\n") else { break };
        let size_str = String::from_utf8_lossy(&src[..pos]);
        let hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(hex, 16) else { break };
        src = &src[pos + 2..];
        if n == 0 || src.len() < n {
            break;
        }
        let take = n.min(cap - out.len());
        out.extend_from_slice(&src[..take]);
        src = &src[n..];
        if src.starts_with(b"\r\n") {
            src = &src[2..];
        }
    }
    out
}

fn post_router_json(
    global: &Path,
    state_root: &Path,
    st: &Settings,
    body_doc: &Value,
    notes: &mut Vec<String>,
) -> Result<(Value, u64), String> {
    let port = st.i64("superfan.router_port");
    if port <= 0 || port > 65535 {
        return Err("its endpoint is unconfigured (superfan.router_port=0), so no model call was made".into());
    }
    let host = st.str("superfan.router_host");
    let port = st.i64("superfan.router_port") as u16;
    let provider = st.str("superfan.provider");
    let answer_cap = ANSWER_BYTES;
    let timeout = Duration::from_secs(st.i64("superfan.model_timeout_s").max(1) as u64);

    let key = resolve_router_key(global, state_root, st, notes);
    if host.is_empty()
        || host.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || key.as_deref().is_some_and(|k| k.contains('\r') || k.contains('\n'))
        || provider.contains('\r')
        || provider.contains('\n')
    {
        return Err("superfan.router_host, its key or superfan.provider holds a character no request may carry (ValueError)".into());
    }
    let at = format!("{host}:{port}");
    let unreached = |e: std::io::Error| format!("{at} was not reached ({e}): {}", who_should_listen(state_root, st, port));
    let body = serde_json::to_vec(body_doc).unwrap_or_default();

    let started = Instant::now();
    let addr = at.to_socket_addrs().and_then(|mut addrs| addrs.next().ok_or_else(|| io::ErrorKind::AddrNotAvailable.into())).map_err(unreached)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(unreached)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nAnthropic-Version: 2023-06-01\r\nX-Provider: {provider}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(ref k) = key {
        req.push_str("x-api-key: ");
        req.push_str(k);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    if stream.write_all(req.as_bytes()).is_err() || stream.write_all(&body).is_err() || stream.flush().is_err() {
        return Err(format!("{at} closed the request before it was sent (IOError)"));
    }
    let mut raw = Vec::new();
    let max_wire = answer_cap.saturating_add(16 * 1024);
    let _ = stream.take(max_wire as u64).read_to_end(&mut raw);
    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(format!("{at} gave no HTTP answer within {}s (InvalidHTTP)", timeout.as_secs()));
    };
    let head = String::from_utf8_lossy(&raw[..sep]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("{at} answered HTTP {status} (HTTPError)"));
    }
    let chunked = head.lines().any(|l| {
        l.split_once(':')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"))
    });
    let payload = if chunked {
        decode_chunked(&raw[sep + 4..], answer_cap)
    } else {
        let slice = &raw[sep + 4..];
        slice[..slice.len().min(answer_cap)].to_vec()
    };
    let doc: Value = serde_json::from_slice(&payload).map_err(|e| format!("{at} answered something that is not JSON: {e}"))?;
    if let Some(id) = doc.get("id").and_then(Value::as_str).filter(|id| id.starts_with("msg_gate_")) {
        return Err(format!("{at} has no model free ({id})"));
    }
    Ok((doc, wall_ms))
}

fn call_router(global: &Path, state_root: &Path, st: &Settings, prompt: &str, notes: &mut Vec<String>) -> Result<String, String> {
    let model = st.str("superfan.model");
    let budget = st.i64("superfan.answer_budget").max(1);
    let mut body_doc = json!({
        "model": model,
        "max_tokens": budget,
        "messages": [{"role": "user", "content": prompt}]
    });
    if !reader_thinks(st) {
        thinking_off(&mut body_doc);
    }
    let (doc, _) = post_router_json(global, state_root, st, &body_doc, notes)?;
    if let Some(blocks) = doc.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    return Ok(t.to_string());
                }
            }
        }
    }
    let at = format!("{}:{}", st.str("superfan.router_host"), st.i64("superfan.router_port") as u16);
    Err(format!("the answer of {at} {}", fleetd_infra::ownerwords::NO_TEXT))
}

/// A seat's own local proxy as a route `seat:<seat>:<model>` names it: where it listens, its client key when its config holds
/// one, and the model asked for.
pub struct SeatDoor {
    pub url: String,
    pub key: Option<String>,
    pub model: String,
}

fn seat_port(state_root: &Path, route: &str, seat: &str) -> Result<i64, String> {
    if seat.is_empty() {
        return Err(format!("route {route:?} names no seat"));
    }
    fleetd_seats::proxy::proxy_port(&key_seat_record(state_root, seat)?).ok_or_else(|| format!("seat {seat} names no proxy port"))
}

/// The door `seat:<seat>:<model>` names, for a caller that writes its own request (fire_cure.rs): the same port and key
/// [`ask_route`] asks with.
pub fn seat_door(global: &Path, state_root: &Path, route: &str) -> Result<SeatDoor, String> {
    let mut parts = route.splitn(3, ':');
    let (kind, seat, model) = (parts.next(), parts.next().unwrap_or(""), parts.next().unwrap_or("").trim());
    if kind != Some("seat") || model.is_empty() {
        return Err(format!("route {route:?} is not seat:<seat>:<model>"));
    }
    let port = seat_port(state_root, route, seat)?;
    let mut st = Settings::load(global);
    st.values.insert("superfan.router_key_ref".into(), Value::String(String::new()));
    st.values.insert("superfan.router_key_seat".into(), Value::String(seat.to_string()));
    let key = resolve_router_key(global, state_root, &st, &mut Vec::new());
    Ok(SeatDoor { url: format!("http://127.0.0.1:{port}/v1/messages"), key, model: model.to_string() })
}

/// The tokens a reader asked through [`ask_route`] may write.
const READER_BUDGET: i64 = 6000;
/// The seconds that many tokens take a busy local model, the prompt's reading included. At superfan's own 60 s the
/// long answers were cut and read as "gave no HTTP answer".
const READER_SECONDS: i64 = 180;

/// Whether a reader asked through [`ask_route`] thinks before it writes.
fn reader_thinks(st: &Settings) -> bool {
    match st.values.get("superfan.reader_think") {
        None => false,
        Some(v) if v.is_boolean() => v.as_bool().unwrap_or(false),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => {
            let s = s.trim().to_ascii_lowercase();
            !s.is_empty() && !matches!(s.as_str(), "false" | "0" | "no" | "off")
        }
        Some(_) => false,
    }
}

/// The knob that turns thinking off on the engine `ask_route`'s `seat:` route reaches: `"thinking": {"type": "disabled"}`, the word `sendcheck` (fleetd-chat `sendcheck.rs:452`, same engine) and the console voice front (`no_think_chat_body`) already send.
fn thinking_off(body: &mut Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("thinking".into(), json!({"type": "disabled"}));
    }
}

pub fn ask_route(global: &Path, state_root: &Path, route: &str, prompt: &str) -> Result<String, String> {
    let mut st = Settings::load(global);
    let timeout_s = st.i64("superfan.model_timeout_s").max(READER_SECONDS) as u64;
    let mut parts = route.splitn(3, ':');
    let kind = parts.next().unwrap_or("");
    match kind {
        "codex" => {
            // The resident's own PATH may not hold the user's bin folder; codex installs there.
            let bin = std::env::var_os("HOME")
                .map(|h| Path::new(&h).join(".local/bin/codex"))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("codex"));
            let mut cmd = Command::new(bin);
            cmd.args(["exec", "--disable", "hooks", "--ephemeral", "--skip-git-repo-check", "-s", "read-only"]);
            if let Some(model) = parts.next().filter(|m| !m.is_empty()) {
                cmd.args(["-m", model]);
            }
            cmd.arg("-").current_dir(std::env::temp_dir());
            let got = capped(&mut cmd, Some(prompt.as_bytes()), Duration::from_secs(timeout_s), 256 * 1024)
                .map_err(|e| format!("codex exec did not start: {e}"))?;
            if !got.finished() {
                return Err(format!("codex exec gave no answer within {timeout_s}s"));
            }
            let out = String::from_utf8_lossy(&got.out).trim().to_string();
            if !got.ok() || out.is_empty() {
                let err: String = String::from_utf8_lossy(&got.err).chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
                return Err(format!("codex exec answered {:?} with no text: {}", got.code(), err.trim()));
            }
            Ok(out)
        }
        "seat" | "router" => {
            if kind == "seat" {
                let seat = parts.next().unwrap_or("");
                let port = seat_port(state_root, route, seat)?;
                st.values.insert("superfan.router_host".into(), Value::String("127.0.0.1".into()));
                st.values.insert("superfan.router_port".into(), Value::from(port));
                st.values.insert("superfan.router_key_ref".into(), Value::String(String::new()));
                st.values.insert("superfan.router_key_seat".into(), Value::String(seat.to_string()));
            }
            if let Some(model) = parts.next().filter(|m| !m.trim().is_empty()) {
                st.values.insert("superfan.model".into(), Value::String(model.trim().to_string()));
            }
            // A local reader thinks before it writes: at superfan's own 700 tokens (sized for a one-line verdict) it ran out
            // before its first word and the answer "carried no text block".
            let budget = st.i64("superfan.answer_budget").max(READER_BUDGET);
            st.values.insert("superfan.answer_budget".into(), Value::from(budget));
            st.values.insert("superfan.model_timeout_s".into(), Value::from(timeout_s));
            let mut notes = Vec::new();
            call_router(global, state_root, &st, prompt, &mut notes)
                .map_err(|why| if notes.is_empty() { why } else { format!("{why} ({})", notes.join("; ")) })
        }
        _ => Err(format!("route {route:?} is none of codex, seat, router")),
    }
}

/// Anthropic `/v1/messages` request body for the measured v2 step-in alignment judge routed through a seat's local proxy (`seat:<seat>:<model>`) or superfan router (`router[:model]`).
pub fn step_in_messages_body(model: &str, system: &str, user: &str, max_tokens: u64) -> Value {
    json!({
        "model": model,
        "system": system,
        "messages": [{"role": "user", "content": user}],
        "temperature": 0.0,
        "max_tokens": max_tokens.max(1),
        "thinking": {"type": "disabled"},
        "enable_thinking": false,
        "reasoning_effort": "none",
        "thinking_token_budget": 0,
        "chat_template_kwargs": {"enable_thinking": false},
    })
}

/// One structured v2 step-in answer returned by [`ask_step_in_route`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepInReply {
    pub text: String,
    pub response: Option<Value>,
    pub wall_ms: u64,
}

/// Ask a `seat:<seat>[:<model>]`, `router[:<model>]`, or `codex[:<model>]` route with the measured v2 step-in judge
/// payload. `seat:` routes go through that seat's own local proxy (`POST /v1/messages` with `x-api-key`), keeping the
/// proxy's one-count-per-card accounting while sending separate `system` + `user`, `temperature: 0`, `max_tokens`,
/// all thinking-off knobs, and returning the raw response JSON + wall latency so `second-time.jsonl` records server
/// token usage even when the text content is empty.
pub fn ask_step_in_route(
    global: &Path,
    state_root: &Path,
    route: &str,
    system: &str,
    user: &str,
    max_tokens: u64,
) -> Result<StepInReply, String> {
    let mut parts = route.splitn(3, ':');
    let kind = parts.next().unwrap_or("");
    match kind {
        "seat" | "router" => {
            let mut st = Settings::load(global);
            if kind == "seat" {
                let seat = parts.next().unwrap_or("");
                let port = seat_port(state_root, route, seat)?;
                st.values.insert("superfan.router_host".into(), Value::String("127.0.0.1".into()));
                st.values.insert("superfan.router_port".into(), Value::from(port));
                st.values.insert("superfan.router_key_ref".into(), Value::String(String::new()));
                st.values.insert("superfan.router_key_seat".into(), Value::String(seat.to_string()));
            }
            let model = parts
                .next()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| st.str("superfan.model"));
            let timeout_s = st.i64("superfan.model_timeout_s").max(1);
            st.values.insert("superfan.model_timeout_s".into(), Value::from(timeout_s));
            let body_doc = step_in_messages_body(&model, system, user, max_tokens);
            let mut notes = Vec::new();
            let (doc, wall_ms) = post_router_json(global, state_root, &st, &body_doc, &mut notes)
                .map_err(|why| if notes.is_empty() { why } else { format!("{why} ({})", notes.join("; ")) })?;
            let text = doc
                .get("content")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            Ok(StepInReply { text, response: Some(doc), wall_ms })
        }
        "codex" => {
            let started = Instant::now();
            let prompt = format!("{system}\n\n{user}");
            let text = ask_route(global, state_root, route, &prompt)?;
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok(StepInReply { text, response: None, wall_ms })
        }
        _ => Err(format!("route {route:?} is none of codex, seat, router")),
    }
}

/// What a landing engine's log says of its main, the oldest first: each push `{sha, ts, by}`, and from when on how many
/// tests were red, with the newest commit a test had answered on, `{at, sha, red}`.
#[derive(Debug, Default)]
pub struct MainRead {
    pub lands: Vec<Value>,
    pub verdicts: Vec<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("superfan-unit-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn audit7_superfan_rejects_router_seat_traversal_and_host_crlf() {
        let global = scratch("audit7-traversal");
        let escaped_proxy = global.join("escaped_proxy");
        fs::create_dir_all(&escaped_proxy).unwrap();
        fs::write(
            escaped_proxy.join("config.yaml"),
            "api-keys:\n  - \"LEAKED_KEY_999\"\n",
        )
        .unwrap();
        fs::write(
            global.join("escape.json"),
            json!({"proxy_dir": escaped_proxy.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(global.join("fleetd-front/seats")).unwrap();
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_seat": "../../escape",
                "superfan.router_host": "127.0.0.1\r\nX-Injected: 1",
                "superfan.router_port": 9999
            })
            .to_string(),
        )
        .unwrap();
        let st = Settings::load(&global);
        let mut notes = Vec::new();
        let state_root = global.join("fleetd-front");
        let leaked = resolve_router_key(&global, &state_root, &st, &mut notes);
        assert!(
            leaked.is_none(),
            "router_key_seat traversal must be refused, got: {leaked:?}"
        );
        let mut call_notes = Vec::new();
        let ans = call_router(&global, &state_root, &st, "hi", &mut call_notes);
        assert!(
            ans.as_ref().is_err_and(|why| why.contains("ValueError") && !why.contains(['\r', '\n'])),
            "CRLF in router_host must be rejected with ValueError before network lookup, got: {ans:?}"
        );
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn router_key_ref_reads_file_and_age_secrets_put_vaults() {
        const PUB: &str = "age1qpzry9x8gf2tvdw0s3jn54khce6mua7lqpzry9x8gf2tvdw0s3jn54khce";
        let root = scratch("vault-door-parity");
        let global = root.join("global");
        let state_root = root.join("state");
        let bin = root.join("bin");
        for d in [&global, &state_root, &bin] {
            fs::create_dir_all(d).unwrap();
        }
        let caller = Some(json!({
            "principal_id": "p-1",
            "name": "superfan-test",
            "capabilities": ["tool_secrets.put"]
        }));

        // 1. File backend: `fleet secrets put` writes `<vault>/<ref>` (no `.secret` suffix).
        let file_vault = root.join("file-vault");
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_ref": "router-key",
                "tool_secrets.backend": "file",
                "tool_secrets.vault": file_vault.to_string_lossy()
            })
            .to_string(),
        )
        .unwrap();
        let put_file_ctx = crate::Duty14Context::new(&state_root, &root)
            .with_global(&global)
            .with_caller(caller.clone())
            .with_stdin("fixture-file-key");
        let put = crate::secrets_cli::cli(&["put", "router-key"], &put_file_ctx);
        assert_eq!(put.rc, 0, "file put failed: {put:?}");
        assert!(file_vault.join("router-key").is_file());
        assert!(!file_vault.join("router-key.secret").exists());

        let st = Settings::load(&global);
        let mut notes = Vec::new();
        let got = resolve_router_key(&global, &state_root, &st, &mut notes);
        assert_eq!(got.as_deref(), Some("fixture-file-key"), "notes={notes:?}");
        assert!(notes.is_empty(), "notes={notes:?}");

        // 2. Age backend: `fleet secrets put` writes `<vault>/<ref>.age` and `<vault>/age-identity.txt`;
        //    decryption pipes ciphertext over stdin to `age -d -i <identity>`.
        let age = bin.join("age");
        fleetd_infra::fs::replace_unsynced(
            &age,
            b"#!/bin/sh\ncase \"$1\" in\n  -e) printf 'age-encryption.org/v1 fake\\n'; tr 'A-Za-z0-9' 'N-ZA-Mn-za-m5-90-4' ;;\n  -d) sed 1d | tr 'N-ZA-Mn-za-m5-90-4' 'A-Za-z0-9' ;;\n  *) exit 2 ;;\nesac\n",
            fleetd_infra::fs::ReplaceOptions { mode: 0o755 },
        )
        .unwrap();
        fleetd_infra::fs::replace_unsynced(
            &bin.join("age-keygen"),
            format!("#!/bin/sh\n[ \"$1\" = -o ] || exit 2\nprintf '# created: fake\\n# public key: {PUB}\\nAGE-SECRET-KEY-1FAKE\\n' > \"$2\"\n").as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o755 },
        )
        .unwrap();
        let age_vault = root.join("age-vault");
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_ref": "router-age-key",
                "tool_secrets.backend": "age",
                "tool_secrets.vault": age_vault.to_string_lossy(),
                "tool_secrets.age_path": age.to_string_lossy()
            })
            .to_string(),
        )
        .unwrap();
        let put_age_ctx = crate::Duty14Context::new(&state_root, &root)
            .with_global(&global)
            .with_caller(caller)
            .with_stdin("fixture-age-key");
        let put = crate::secrets_cli::cli(&["put", "router-age-key"], &put_age_ctx);
        assert_eq!(put.rc, 0, "age put failed: {put:?}");
        assert!(age_vault.join("router-age-key.age").is_file());
        assert!(age_vault.join("age-identity.txt").is_file());

        let st = Settings::load(&global);
        let mut notes = Vec::new();
        let got = resolve_router_key(&global, &state_root, &st, &mut notes);
        assert_eq!(got.as_deref(), Some("fixture-age-key"), "notes={notes:?}");
        assert!(notes.is_empty(), "notes={notes:?}");

        fs::remove_file(age_vault.join("age-identity.txt")).unwrap();
        let mut missing_id_notes = Vec::new();
        let got = resolve_router_key(&global, &state_root, &st, &mut missing_id_notes);
        assert!(got.is_none(), "missing identity must not return a key: {got:?}");
        assert!(
            missing_id_notes.iter().any(|n| n.ends_with(": secret_key_denied")),
            "expected secret_key_denied, got: {missing_id_notes:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn router_key_ref_fails_closed_without_creating_vault_and_sanitizes_refusal_codes() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = scratch("vault-refusals");
        let global = root.join("global");
        let state_root = root.join("state");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&state_root).unwrap();

        // Missing vault directory must refuse `secret_missing` without creating it.
        let missing_vault = root.join("never-created-vault");
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_ref": "router-key",
                "tool_secrets.backend": "file",
                "tool_secrets.vault": missing_vault.to_string_lossy()
            })
            .to_string(),
        )
        .unwrap();
        let st = Settings::load(&global);
        let mut notes = Vec::new();
        assert!(resolve_router_key(&global, &state_root, &st, &mut notes).is_none());
        assert!(!missing_vault.exists(), "read must never create a missing vault directory");
        assert!(
            notes.iter().any(|n| n.ends_with(": secret_missing")),
            "expected secret_missing, got: {notes:?}"
        );

        // Sealed 0700 file vault for refusal-word checks.
        let vault = root.join("sealed-vault");
        fs::create_dir_all(&vault).unwrap();
        fs::set_permissions(&vault, fs::Permissions::from_mode(0o700)).unwrap();

        // Reserved identity filename must never be readable as a secret reference (`secret_scope_denied`).
        let id_file = vault.join("age-identity.txt");
        fs::write(&id_file, "AGE-SECRET-KEY-1NEVERLEAK\n").unwrap();
        fs::set_permissions(&id_file, fs::Permissions::from_mode(0o600)).unwrap();

        // Oversized secret past `tool_secrets.max_bytes` -> `secret_vault_unsafe`.
        let big_file = vault.join("oversized");
        fs::write(&big_file, "1234567890123456").unwrap();
        fs::set_permissions(&big_file, fs::Permissions::from_mode(0o600)).unwrap();

        // Symlinked secret -> `secret_vault_unsafe`.
        let outside = root.join("outside.txt");
        fs::write(&outside, "leak-me").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&outside, vault.join("linked")).unwrap();

        // World-readable 0644 secret -> `secret_vault_unsafe`.
        let wide = vault.join("wide-mode");
        fs::write(&wide, "wide-secret").unwrap();
        fs::set_permissions(&wide, fs::Permissions::from_mode(0o644)).unwrap();

        for (key_ref, want_code) in [
            ("age-identity.txt", "secret_scope_denied"),
            ("../escape", "secret_scope_denied"),
            ("oversized", "secret_vault_unsafe"),
            ("linked", "secret_vault_unsafe"),
            ("wide-mode", "secret_vault_unsafe"),
        ] {
            fs::write(
                global.join("settings.json"),
                json!({
                    "superfan.router_key_ref": key_ref,
                    "tool_secrets.backend": "file",
                    "tool_secrets.vault": vault.to_string_lossy(),
                    "tool_secrets.max_bytes": 8
                })
                .to_string(),
            )
            .unwrap();
            let st = Settings::load(&global);
            let mut notes = Vec::new();
            let got = resolve_router_key(&global, &state_root, &st, &mut notes);
            assert!(got.is_none(), "ref {key_ref:?} must be refused, got: {got:?}");
            assert!(
                notes.iter().any(|n| n.ends_with(&format!(": {want_code}"))),
                "ref {key_ref:?} expected {want_code}, got: {notes:?}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }
}
