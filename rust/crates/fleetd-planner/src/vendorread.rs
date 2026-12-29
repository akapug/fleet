//! THE WALLS: a seat EVERY key of whose proxy reads a window at 100% with its reset ahead is stated
//! walled (source programmatic, by vendorread) until its first key frees; a wall the meter stated lifts when the meter
//! reads one of the seat's keys below the wall. `vendorread.state_walls` off is the rollback.

use crate::settings::Settings;
use crate::stated;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::curlcfg::curl_quote;
use fleetd_infra::json::truthy;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const RECORD_V: u64 = 1;
/// The bound a proxy config is read under: a text config naming keys and an auth dir, never a large document.
const CONFIG_MAX_BYTES: u64 = 1 << 20;
pub const GO_API: &str = "https://opencode.ai/zen/go/v1";
pub const GO_WINDOWS: [&str; 3] = ["5h", "weekly", "monthly"];
pub const WALL_BY: &str = "vendorread";
const GO: &str = "opencode-go";
const GO_METER: [(&str, u64); 3] = [("rolling", 300), ("weekly", 10080), ("monthly", 43200)];
pub const ZAI_API: &str = "https://api.z.ai/api/anthropic";
pub const ZAI_QUOTA: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const ZAI: &str = "zai";
const AGY_DEFAULT_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
const AGY_ENDPOINTS: [&str; 3] = ["daily-cloudcode-pa.googleapis.com", "cloudcode-pa.googleapis.com", "daily-cloudcode-pa.sandbox.googleapis.com"];
const AGY: &str = "antigravity";
pub const ANTIGRAVITY_OFF: &str = "not read: AGY quota is only sanctioned through agy itself (vendorread.antigravity_quota off, owner policy 2026-12-02)";
const API_KEY: &str = "api-key";
const OAUTH: &str = "oauth";
pub const PROVIDERS: [(&str, &str, &str); 3] = [(GO, "opencodeGo", API_KEY), (ZAI, "zai", API_KEY), (AGY, "gemini", OAUTH)];
pub const PROVIDER_KEY: &str = "key";
/// The bound a key card or an auth file is read under: one key, one small login record.
const CARD_MAX_BYTES: u64 = 1 << 16;
/// The bound one meter's answer is read under: a few windows of JSON, never a large document.
const REPLY_MAX_BYTES: usize = 1 << 20;
const REPLY_TOO_LARGE: &str = "the answer exceeds its byte bound";

fn num(v: &Value) -> Option<f64> { v.as_f64().filter(|f| f.is_finite()) }

// -- the record ------------------------------------------------------------------------------------------------------------
pub fn record_path(root: &Path, _s: &Settings) -> PathBuf { root.join(".state").join("vendor-usage.json") }

pub fn load(root: &Path, s: &Settings) -> Result<Option<Value>, String> {
    crate::meters::load_record(&record_path(root, s), "the vendor meter record", RECORD_V, |doc| {
        doc["providers"].is_object().then_some(()).ok_or("expected a providers object")
    })
}

/// One `openai-compatibility:` provider block: its name, base url and api keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Block {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_keys: Vec<String>,
}

fn scalar(text: &str) -> Option<String> {
    let text = text.trim();
    let first = text.chars().next()?;
    if text.len() >= 2 && (first == '"' || first == '\'') {
        return text[1..].find(first).map(|end| text[1..1 + end].to_owned());
    }
    let cut = text.find(" #").map_or(text, |c| &text[..c]).trim();
    (!cut.is_empty()).then(|| cut.to_owned())
}

pub fn provider_blocks(text: &str) -> Vec<Block> { list_blocks(text, "openai-compatibility:") }

pub fn claude_key_blocks(text: &str) -> Vec<Block> { list_blocks(text, "claude-api-key:") }

/// One top-level list's blocks, read as `provider_blocks` describes. An item's own first row may name the block, its key
/// or its base url (`- name:` in an openai-compatibility list, `- api-key:` in a claude-api-key list).
fn list_blocks(text: &str, head: &str) -> Vec<Block> {
    let mut lines = text.lines();
    if !lines.by_ref().any(|l| l.starts_with(head)) { return Vec::new(); }
    let (mut blocks, mut cur, mut item_indent): (Vec<Block>, Option<Block>, Option<usize>) = (Vec::new(), None, None);
    for line in lines {
        let stripped = line.trim();
        if !stripped.is_empty() && !line.starts_with([' ', '\t']) && !line.starts_with("- ") { break; }
        if stripped.is_empty() || stripped.starts_with('#') { continue; }
        let indent = line.len() - line.trim_start().len();
        if let Some(first) = stripped.strip_prefix("- ").filter(|_| item_indent.is_none_or(|i| i == indent)) {
            blocks.extend(cur.take());
            let mut block = Block::default();
            let first = first.trim_start();
            if let Some(rest) = first.strip_prefix("name:") { block.name = scalar(rest); }
            else if let Some(rest) = first.strip_prefix("base-url:") { block.base_url = scalar(rest); }
            else if let Some(rest) = first.strip_prefix("api-key:") { block.api_keys.extend(scalar(rest)); }
            (cur, item_indent) = (Some(block), Some(indent));
            continue;
        }
        let Some(block) = cur.as_mut() else { continue };
        if let Some(rest) = stripped.strip_prefix("base-url:") { block.base_url = scalar(rest); }
        else if let Some(rest) = stripped.strip_prefix("- api-key:").or_else(|| stripped.strip_prefix("api-key:")) { block.api_keys.extend(scalar(rest)); }
    }
    blocks.extend(cur);
    blocks
}

pub fn mask(value: &str) -> String {
    let text = if value.is_empty() { "?" } else { value };
    if let Some((user, domain)) = text.split_once('@') { return format!("{}…@{domain}", user.chars().take(1).collect::<String>()); }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > 12 { format!("{}…{}", chars[..6].iter().collect::<String>(), chars[chars.len() - 4..].iter().collect::<String>()) }
    else { format!("{}…", chars.iter().take(2).collect::<String>()) }
}

/// One seat proxy's directory as the discovery finds it: its config, the families riding it, and `{seat: family}` of
/// every seat it serves (the seats a wall on its keys holds).
#[derive(Clone, Debug, Default)]
pub struct ProxyDir {
    pub config: PathBuf,
    pub families: Vec<String>,
    pub seats: BTreeMap<String, String>,
}

/// A credential's secret, held for its one request: its Debug prints the mask, it has no Display and it is never serialized,
/// so a key cannot reach the record, a log line or a reason by formatting a `Cred`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret { Secret(value.into()) }
    fn expose(&self) -> &str { &self.0 }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "Secret({})", mask(&self.0)) }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cred {
    pub provider: String,
    pub kind: String,
    pub label: String,
    /// The vendor's base url (an api key's) or endpoint (an antigravity login's).
    pub base_url: String,
    pub config: PathBuf,
    pub families: Vec<String>,
    pub seats: BTreeMap<String, String>,
    /// A second key shared this display label and was not read: no wall is stated on its label.
    pub wall_ambiguous: bool,
    pub secret: Option<Secret>,
}

fn label(provider: &str, key: &str) -> String {
    if provider == ZAI { format!("{provider}#{}", &fleetd_infra::crypto::sha256_hex(key.as_bytes())[..8]) } else { mask(key) }
}
fn usable(key: &str) -> bool { !key.is_empty() && !key.chars().any(char::is_whitespace) }
fn base_of(provider: &str) -> &'static str { if provider == ZAI { ZAI_API } else { GO_API } }

fn config_credentials(dir: &ProxyDir) -> Vec<Cred> {
    let Ok(raw) = fleetd_infra::filecache::read_bounded(&dir.config, CONFIG_MAX_BYTES) else { return Vec::new() };
    let Ok(text) = std::str::from_utf8(&raw) else { return Vec::new() };
    let mut out = Vec::new();
    for (provider, blocks) in [(GO, provider_blocks(text)), (ZAI, claude_key_blocks(text))] {
        for block in blocks.into_iter().filter(|b| b.base_url.as_deref().map(|u| u.trim_end_matches('/')) == Some(base_of(provider))) {
            for key in block.api_keys.iter().filter(|k| usable(k)) {
                out.push(Cred {
                    provider: provider.into(), kind: API_KEY.into(), label: label(provider, key), base_url: base_of(provider).into(),
                    config: dir.config.clone(), families: dir.families.clone(), seats: dir.seats.clone(), wall_ambiguous: false,
                    secret: Some(Secret::new(key.as_str())),
                });
            }
        }
    }
    out.extend(auth_credentials(text, dir));
    out
}

fn auth_credentials(text: &str, dir: &ProxyDir) -> Vec<Cred> {
    let Some(found) = text.lines().find_map(|l| l.strip_prefix("auth-dir:")).and_then(scalar) else { return Vec::new() };
    let auth_dir = crate::key429::proxylog::expand(&found);
    let Ok(entries) = std::fs::read_dir(&auth_dir) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.ends_with(".json")).collect();
    names.sort();
    names.into_iter().filter_map(|name| {
        let path = auth_dir.join(&name);
        let raw = fleetd_infra::filecache::read_bounded(&path, CARD_MAX_BYTES).ok()?;
        let Value::Object(login) = serde_json::from_slice::<Value>(&raw).ok()? else { return None };
        let kind = login.get("type").and_then(Value::as_str).unwrap_or_default().to_lowercase();
        if !["antigravity", "gemini", "google"].contains(&kind.as_str()) { return None; }
        let endpoint = login.get("antigravity_capability_hints").and_then(|h| h.get("endpoint")).and_then(Value::as_str)
            .filter(|e| !e.is_empty()).unwrap_or(AGY_DEFAULT_ENDPOINT).to_owned();
        if !AGY_ENDPOINTS.iter().any(|host| endpoint.contains(host)) { return None; }
        let who = login.get("email").and_then(Value::as_str).filter(|e| !e.is_empty()).unwrap_or(&name);
        Some(Cred {
            provider: AGY.into(), kind: OAUTH.into(), label: mask(who), base_url: endpoint, config: path,
            families: dir.families.clone(), seats: dir.seats.clone(), wall_ambiguous: false, secret: None,
        })
    }).collect()
}

fn key_cards(root: &Path, records: &[&Value]) -> Vec<Cred> {
    PROVIDERS.iter().filter(|(_, _, kind)| *kind == API_KEY).filter_map(|&(provider, _, _)| {
        let path = root.join("providers").join(provider).join(PROVIDER_KEY);
        let bytes = fleetd_infra::filecache::read_bounded(&path, CARD_MAX_BYTES).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        let key = text.trim();
        if !usable(key) { return None; }
        let families: BTreeSet<String> = records.iter().filter(|r| r["provider"].as_str() == Some(provider))
            .filter_map(|r| r["family"].as_str().filter(|f| !f.is_empty()).map(str::to_owned)).collect();
        Some(Cred {
            provider: provider.into(), kind: API_KEY.into(), label: label(provider, key), base_url: base_of(provider).into(),
            config: path, families: families.into_iter().collect(), seats: BTreeMap::new(), wall_ambiguous: false, secret: Some(Secret::new(key)),
        })
    }).collect()
}

fn one_per_account(all: Vec<Cred>) -> Vec<Cred> {
    let mut out: Vec<Cred> = Vec::new();
    for cred in all {
        if let Some(prior) = out.iter_mut().find(|c| c.provider == cred.provider && c.label == cred.label) {
            let fams: BTreeSet<String> = prior.families.iter().chain(&cred.families).cloned().collect();
            prior.families = fams.into_iter().collect();
            for (seat, fam) in cred.seats { prior.seats.entry(seat).or_insert(fam); }
            if cred.provider == GO && cred.secret != prior.secret { prior.wall_ambiguous = true; }
        } else { out.push(cred); }
    }
    out
}

pub fn proxy_credentials(dirs: &[ProxyDir]) -> Vec<Cred> { one_per_account(dirs.iter().flat_map(config_credentials).collect()) }

pub fn credentials(root: &Path, s: &Settings) -> Vec<Cred> {
    let mut all = proxy_credentials(&proxy_dirs(root, s));
    let register = crate::capacity::read_register_with_front(root, s).unwrap_or_default();
    let records: Vec<&Value> = register.values().filter_map(|seat| seat.record.as_ref()).collect();
    all.extend(key_cards(root, &records));
    one_per_account(all)
}

/// One GET to a vendor meter. Its Authorization header carries a secret, so it has no Debug.
pub struct Request<'a> {
    pub url: &'a str,
    pub headers: Vec<(&'static str, String)>,
    pub timeout_s: f64,
}

pub trait Opener: Send {
    fn get(&self, req: &Request<'_>) -> Result<(u16, Vec<u8>), String>;
}

impl<F: Fn(&Request<'_>) -> Result<(u16, Vec<u8>), String> + Send> Opener for F {
    fn get(&self, req: &Request<'_>) -> Result<(u16, Vec<u8>), String> { self(req) }
}

/// The workspace's HTTP client: `curl -q` (no .curlrc), as offpeak.rs and upstream_watch.rs use it. The whole request,
/// its key among the headers, rides curl's config on stdin, never its argv. Redirects are not followed: the vendor cannot
/// choose another destination. HTTP error statuses still return their status; the reply is bounded by `REPLY_MAX_BYTES`.
pub struct Curl;

/// The config `Curl` hands curl on stdin for one request. A header with an empty value is sent as `Name;` (curl's way to
/// send it empty; `Name:` would drop it): the OpenCode Go edge needs the empty User-Agent itself. Every quoted value goes
/// through the one encoder (`fleetd_infra::curlcfg::curl_quote`), so this crate's escapes cannot drift from the others'.
fn curl_config(req: &Request<'_>) -> String {
    let mut config = Vec::new();
    config.extend_from_slice(b"url = ");
    curl_quote(&mut config, req.url.as_bytes());
    config.extend_from_slice(format!("\nmax-time = {}\nsilent\nwrite-out = \"\\n%{{http_code}}\"\n", req.timeout_s.max(1.0)).as_bytes());
    for (name, value) in &req.headers {
        let line = if value.is_empty() { format!("{name};") } else { format!("{name}: {value}") };
        config.extend_from_slice(b"header = ");
        curl_quote(&mut config, line.as_bytes());
        config.push(b'\n');
    }
    // curl_quote only ever replaces ASCII bytes with ASCII escape sequences, so the bytes of a valid-UTF-8
    // request stay valid UTF-8; this conversion cannot fail.
    String::from_utf8(config).expect("curl_quote keeps the config valid UTF-8")
}

impl Opener for Curl {
    fn get(&self, req: &Request<'_>) -> Result<(u16, Vec<u8>), String> {
        let mut child = Command::new("curl").args(["-q", "--config", "-"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|_| "OSError".to_owned())?;
        let fed = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(curl_config(req).as_bytes()).is_ok());
        let mut raw = Vec::new();
        let read = fed && child.stdout.take().is_some_and(|out| out.take(REPLY_MAX_BYTES as u64 + 5).read_to_end(&mut raw).is_ok());
        if !read || raw.len() > REPLY_MAX_BYTES + 4 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if read { REPLY_TOO_LARGE } else { "OSError" }.into());
        }
        match child.wait().map_err(|_| "OSError".to_owned())?.code() {
            Some(0) => {}
            Some(28) => return Err("TimeoutError".into()),
            _ => return Err("URLError".into()),
        }
        let cut = raw.iter().rposition(|b| *b == b'\n').ok_or("URLError")?;
        let status = std::str::from_utf8(&raw[cut + 1..]).ok().and_then(|c| c.trim().parse().ok()).ok_or("URLError")?;
        raw.truncate(cut);
        Ok((status, raw))
    }
}

fn http_json(opener: &dyn Opener, url: &str, headers: Vec<(&'static str, String)>, timeout_s: f64) -> Result<Value, String> {
    let mut all = vec![("Content-Type", "application/json".to_owned())];
    all.extend(headers);
    // Only locally defined classes may enter the record; a transport's diagnostic can include request details.
    let (status, body) = opener.get(&Request { url, headers: all, timeout_s }).map_err(|why| match why.as_str() {
        "TimeoutError" => "TimeoutError",
        "OSError" => "OSError",
        REPLY_TOO_LARGE => REPLY_TOO_LARGE,
        _ => "URLError",
    })?;
    if !(200..300).contains(&status) { return Err(format!("http_{status}")); }
    if body.is_empty() { return Ok(Value::Null); }
    serde_json::from_slice(&body).map_err(|_| "JSONDecodeError".to_owned())
}

fn go_reset(v: &Value) -> Value {
    v.as_str().filter(|t| t.as_bytes().get(10) == Some(&b'T'))
        .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
        .map_or(Value::Null, |t| json!(t.as_unix_f64().floor() as i64))
}

fn window_number(v: Option<&Value>) -> String { match v { Some(Value::Number(n)) => n.to_string(), _ => "None".into() } }
fn round_to(x: f64, places: i32) -> f64 { let f = 10f64.powi(places); (x * f).round() / f }

fn go_windows(key: &Secret, opener: &dyn Opener, timeout_s: f64) -> Result<Vec<Value>, String> {
    let headers = vec![("Authorization", format!("Bearer {}", key.expose())), ("User-Agent", String::new())];
    let payload = http_json(opener, &format!("{GO_API}/usage"), headers, timeout_s)?;
    let Some(usage) = payload.get("usage").filter(|u| u.is_object()) else { return Err("shape-changed".into()) };
    let out: Vec<Value> = GO_METER.iter().zip(GO_WINDOWS).filter_map(|((name, minutes), label)| {
        let row = &usage[*name];
        Some(json!({"label": label, "used_percent": num(&row["percent"])?, "window_min": minutes, "reset_at": go_reset(&row["resetsAt"])}))
    }).collect();
    if out.is_empty() { Err("no window named".into()) } else { Ok(out) }
}

fn zai_windows(key: &Secret, opener: &dyn Opener, timeout_s: f64) -> Result<Vec<Value>, String> {
    let headers = vec![("Authorization", key.expose().to_owned()), ("Accept-Language", "en-US,en".to_owned())];
    let payload = http_json(opener, ZAI_QUOTA, headers, timeout_s)?;
    let Some(limits) = payload.get("data").and_then(|d| d.get("limits")).and_then(Value::as_array) else {
        // The vendor's diagnostic is untrusted and may echo authorization; record just the refusal class.
        return Err(if payload.get("msg").is_some_and(truthy) { "refused" } else { "shape-changed" }.into());
    };
    let mut out: Vec<Value> = Vec::new();
    for row in limits.iter().filter_map(Value::as_object) {
        let field = |k: &str| row.get(k).and_then(num);
        let used = match (field("usage"), field("currentValue")) {
            (Some(size), Some(u)) if size != 0.0 => Some(round_to(100.0 * u / size, 2)),
            _ => field("percentage"),
        };
        let Some(used) = used else { continue };
        let per = row.get("unit").and_then(Value::as_i64).and_then(|u| match u { 3 => Some(60), 6 => Some(10080), _ => None });
        let minutes = match (per, field("number")) { (Some(p), Some(n)) if n != 0.0 => Some((p as f64 * n) as i64), _ => None };
        let mut label = match minutes {
            Some(300) => "5h".to_owned(),
            Some(10080) => "weekly".to_owned(),
            Some(m) if m != 0 => format!("{m}min"),
            _ => format!("unit{} x{}", window_number(row.get("unit")), window_number(row.get("number"))),
        };
        let kind = row.get("type").and_then(Value::as_str).filter(|k| matches!(*k, "CREDIT_LIMIT" | "TOKENS_LIMIT" | "TIME_LIMIT"));
        if kind == Some("TIME_LIMIT") { label = format!("mcp {label}"); }
        while out.iter().any(|w| w["label"].as_str() == Some(label.as_str())) { label.push('+'); }
        let reset_at = field("nextResetTime").map_or(Value::Null, |r| json!(if r > 1e11 { r / 1000.0 } else { r }));
        out.push(json!({"label": label, "used_percent": used.clamp(0.0, 100.0), "window_min": minutes, "reset_at": reset_at, "kind": kind}));
    }
    if out.is_empty() { Err("no window named".into()) } else { Ok(out) }
}

pub fn probe(cred: &Cred, opener: &dyn Opener, timeout_s: f64) -> Result<Vec<Value>, String> {
    if cred.kind == OAUTH { return Err(ANTIGRAVITY_OFF.into()); }
    let Some(key) = cred.secret.as_ref().filter(|_| cred.kind == API_KEY) else { return Err("unknown kind".into()) };
    match cred.provider.as_str() {
        GO => go_windows(key, opener, timeout_s),
        ZAI => zai_windows(key, opener, timeout_s),
        _ => Err("unknown provider".into()),
    }
}

pub fn read_once(creds: &[Cred], now: f64, opener: &dyn Opener, _s: &Settings) -> Value {
    let timeout_s = 20.0_f64;
    let mut providers: Map<String, Value> = Map::new();
    let mut families: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut drawn_by: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for cred in creds {
        let pool = PROVIDERS.iter().find(|p| p.0 == cred.provider).map_or(cred.provider.as_str(), |p| p.1);
        let slot = providers.entry(cred.provider.clone())
            .or_insert_with(|| json!({"pool": pool, "kind": cred.kind, "accounts": {}, "families": [], "why": null}));
        families.entry(cred.provider.clone()).or_default().extend(cred.families.iter().cloned());
        drawn_by.entry(cred.provider.clone()).or_default().extend(cred.seats.keys().cloned());
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe(cred, opener, timeout_s)))
            .unwrap_or_else(|_| Err("the probe panicked".into()));
        slot["accounts"][cred.label.as_str()] = match read {
            Ok(windows) => {
                let mut binding = &windows[0];
                for w in &windows { if num(&w["used_percent"]) > num(&binding["used_percent"]) { binding = w; } }
                let used = num(&binding["used_percent"]).unwrap_or_default();
                json!({"used_pct": used, "left_pct": round_to(100.0 - used, 1), "window_min": binding["window_min"],
                       "reset_at": binding["reset_at"], "windows": windows, "why": null})
            }
            Err(why) => json!({"used_pct": null, "left_pct": null, "window_min": null, "reset_at": null, "windows": [], "why": why}),
        };
    }
    for (provider, fams) in families { providers[&provider]["families"] = json!(fams); }
    for (provider, seats) in drawn_by {
        if !seats.is_empty() {
            providers[&provider]["drawn_by"] = json!(seats);
        }
    }
    json!({"v": RECORD_V, "at": now, "providers": providers, "why": null})
}

/// Each account's pace: the pass's readings of its binding window over the last day, kept in the record beside it and
/// paced as the AGY meter's are (`agymeter::meter_pace`), over the shortest window they cover. Another binding window
/// starts over: its level says nothing about this one.
fn with_pace(mut rec: Value, prev: Option<&Value>, s: &Settings, now: f64) -> Value {
    for (provider, slot) in rec["providers"].as_object_mut().into_iter().flatten() {
        let before = prev.map(|p| &p["providers"][provider.as_str()]["history"]);
        let mut history = Map::new();
        for (label, account) in slot["accounts"].as_object_mut().into_iter().flatten() {
            let held = before.map(|h| &h[label.as_str()]).filter(|h| h.is_object());
            let Some(left) = num(&account["left_pct"]) else {
                if let Some(h) = held { history.insert(label.clone(), h.clone()); }
                continue;
            };
            let window = account["window_min"].clone();
            let mut samples: Vec<Value> = held.filter(|h| h["window_min"] == window).and_then(|h| h["samples"].as_array())
                .into_iter().flatten().filter(|p| p[0].as_f64().is_some_and(|t| t >= now - crate::agymeter::PACE_DAY_S && t < now))
                .cloned().collect();
            samples.push(json!([now, left / 100.0]));
            let samples = Value::Array(samples);
            let paces = crate::agymeter::meter_pace(&samples, now, s, provider, Some(label), None);
            if let Some(p) = paces.as_array().into_iter().flatten().find(|p| p["pct_per_h"].is_number()) {
                (account["burn_pct_h"], account["burn_window"]) = (p["pct_per_h"].clone(), p["window"].clone());
            }
            history.insert(label.clone(), json!({"window_min": window, "samples": samples}));
        }
        slot["history"] = Value::Object(history);
    }
    rec
}

pub fn write_record(root: &Path, s: &Settings, rec: &Value) -> Result<(), String> {
    let path = record_path(root, s);
    if let Some(dir) = path.parent() {
        fleetd_infra::fs::create_private_dirs(dir).map_err(|e| format!("the vendor meter record's folder: {e}"))?;
    }
    let bytes = serde_json::to_vec(rec).map_err(|e| format!("the vendor meter record did not encode: {e}"))?;
    match fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
        Ok(()) | Err(fleetd_infra::fs::ReplaceError::PublishedButNotSynced(_)) => Ok(()),
        Err(e) => Err(format!("the vendor meter record did not write: {e}")),
    }
}

/// One seat whose every Go key read complete: the key that frees first, its binding window's label (None: it has room
/// now), and that key's windows in the record's order as (label, used percent, reset).
struct SeatReading {
    seat: String,
    family: String,
    label: String,
    binding: Option<String>,
    windows: Vec<(String, f64, Option<f64>)>,
}

fn go_seat_readings(rec: &Value, creds: &[Cred], now: f64, wall_pct: f64) -> Vec<SeatReading> {
    type Key = (f64, Option<String>, Vec<(String, f64, Option<f64>)>);
    let mut keys: BTreeMap<String, Key> = BTreeMap::new();
    let expected_names: BTreeSet<&str> = GO_WINDOWS.into_iter().collect();
    for (label, account) in rec["providers"][GO]["accounts"].as_object().into_iter().flatten() {
        if truthy(&account["why"]) { continue; }
        let Some(windows) = account["windows"].as_array().into_iter().flatten()
            .map(|w| Some((w["label"].as_str()?.to_owned(), num(&w["used_percent"])?, num(&w["reset_at"]))))
            .collect::<Option<Vec<_>>>() else { continue };
        let named: BTreeSet<&str> = windows.iter().map(|w| w.0.as_str()).collect();
        if named != expected_names || windows.len() != GO_WINDOWS.len() || windows.iter().any(|w| !(0.0..=100.0).contains(&w.1)) { continue; }
        let spent: Vec<&(String, f64, Option<f64>)> = windows.iter().filter(|w| w.1 >= wall_pct).collect();
        if spent.iter().any(|w| w.2.is_none_or(|r| r <= now)) { continue; }
        let mut binding: Option<&(String, f64, Option<f64>)> = None;
        for w in &spent { if binding.is_none_or(|b| w.2 > b.2) { binding = Some(*w); } }
        let (frees, bname) = (binding.and_then(|b| b.2).unwrap_or(now), binding.map(|b| b.0.clone()));
        keys.insert(label.clone(), (frees, bname, windows));
    }
    let mut seats: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for cred in creds.iter().filter(|c| c.provider == GO) {
        if cred.wall_ambiguous { keys.remove(&cred.label); }
        for (seat, family) in &cred.seats {
            seats.entry(seat.clone()).or_insert_with(|| (family.clone(), BTreeSet::new())).1.insert(cred.label.clone());
        }
    }
    seats.into_iter().filter_map(|(seat, (family, labels))| {
        if !labels.iter().all(|l| keys.contains_key(l)) { return None; }
        let label = labels.iter().min_by(|a, b| keys[*a].0.total_cmp(&keys[*b].0).then_with(|| a.cmp(b)))?;
        let (_, binding, windows) = keys[label].clone();
        Some(SeatReading { seat, family, label: label.clone(), binding, windows })
    }).collect()
}

pub fn state_walls(root: &Path, s: &Settings, rec: &Value, creds: &[Cred], now: f64) -> Vec<String> {
    if !s.flag("vendorread.state_walls") { return Vec::new(); }
    let wall_pct = 100.0;
    let readings = go_seat_readings(rec, creds, now, wall_pct);
    if readings.is_empty() { return Vec::new(); }
    let (ttl, file) = (stated::ttl_s(s), stated::path(root));
    let Ok(_held) = stated::lock(s, &file) else { return vec!["vendor walls: the ledger lock was not acquired".into()] };
    let (rows, why) = stated::load_at(&file);
    let unread = why.map(|why| format!("vendor walls: {why}"));
    // A ledger with no row that reads is not known to be empty: an owner's row may stand in it, so nothing is stated.
    if rows.is_empty() && unread.is_some() { return unread.into_iter().collect(); }
    let (newest, membership, mut said) = (stated::newest(&rows), stated::account_seats(&rows), Vec::from_iter(unread));
    'seats: for r in readings {
        let account = (stated::family_word(&r.family), r.seat.clone());
        if membership.get(&account).is_some_and(|seats| seats.iter().any(|x| *x != r.seat)) { continue; }
        let frees_at = r.windows.iter().find(|w| Some(&w.0) == r.binding.as_ref()).and_then(|w| w.2).unwrap_or(now);
        let mut batch = Vec::new();
        for (name, used, reset) in &r.windows {
            let old = newest.get(&(account.0.clone(), account.1.clone(), name.clone())).copied();
            let active = old.is_some_and(|o| stated::standing(o, now, wall_pct, ttl) == Some(stated::Standing::Wall));
            let owned = old.is_some_and(|o| o.source == "programmatic" && o.by.as_deref() == Some(WALL_BY));
            if old.is_some_and(|o| o.read_at > now || (active && !owned)) { continue; }
            let why = if r.binding.as_ref() == Some(name) {
                if old.is_some_and(|o| owned && active && (o.used_pct, o.resets_at) == (*used, *reset) && now - o.read_at < ttl / 2.0) { continue; }
                "every key is spent; this key frees first"
            } else if old.is_some_and(|o| owned && active && (*used < wall_pct || o.resets_at.is_some_and(|t| t > frees_at))) {
                "this key's reading supersedes the prior vendor wall"
            } else { continue };
            let note = format!("vendor meter: {GO} key {}; {why}", r.label);
            match stated::make_row(&r.family, &r.seat, name, *used, *reset, now, "programmatic", WALL_BY, std::slice::from_ref(&r.seat), Some(note.as_str())) {
                Ok(row) => batch.push(row),
                Err(e) => { said.push(format!("{}: vendor walls did not validate: {e}", r.seat)); continue 'seats; }
            }
        }
        if batch.is_empty() { continue; }
        if stated::append_unlocked(&file, &batch).is_ok() {
            said.extend(batch.iter().map(|row| format!("{}: stated {} {}%", r.seat, row["window"].as_str().unwrap_or_default(), stated::g(row["used_pct"].as_f64().unwrap_or_default()))));
        } else { said.push(format!("{}: vendor walls did not write", r.seat)); }
    }
    said
}

pub fn proxy_dirs(root: &Path, s: &Settings) -> Vec<ProxyDir> {
    let (seats_dir, mut by_dir) = (s.path(root, "planner.seats_dir"), BTreeMap::<PathBuf, ProxyDir>::new());
    for (name, seat) in &crate::capacity::read_register_with_front(root, s).unwrap_or_default() {
        let Some(rec) = seat.record.as_ref() else { continue };
        let text = |k: &str| rec[k].as_str().filter(|v| !v.is_empty());
        // No folder of its own: `<seats dir>/<seat>`, which a name that is no seat name (`..`, a `/`) never names.
        let dir = match text("proxy_dir").or_else(|| text("directory")) {
            Some(d) => PathBuf::from(d),
            None => match fleetd_seats::record::seat_dir(&seats_dir, name) {
                Ok(d) => d,
                Err(_) => continue,
            },
        };
        let config = dir.join("config.yaml");
        if !config.is_file() || !(text("harness") == Some("claude-proxy") || text("proxy_dir").is_some()) { continue; }
        let family = text("family").unwrap_or(name).to_owned();
        let held = by_dir.entry(std::fs::canonicalize(&dir).unwrap_or(dir)).or_insert_with(|| ProxyDir { config, ..ProxyDir::default() });
        if !held.families.contains(&family) { held.families.push(family.clone()); held.families.sort(); }
        held.seats.insert(name.clone(), family);
    }
    by_dir.into_values().collect()
}

/// OFF THE CLOCK. Duty 5's clock runs every timer's body on one thread, and a probe is up to `vendorread.timeout_s` per
/// Oldest a vendor usage record may be and still read as a fresh reading (seconds).
pub const MAX_AGE_S: f64 = 2400.0;
/// Seconds a vendor probe worker may stay in flight before a look reports it stalled.
const INFLIGHT_CAP_S: f64 = 600.0;

pub struct Pass {
    root: PathBuf,
    /// Shared with the worker, which holds the lock for one probe; the clock thread never takes it (`run` starts a worker
    /// only when none is in flight). `tick` takes it, for a caller that wants the pass run where it stands.
    opener: Arc<Mutex<Box<dyn Opener>>>,
    /// Optional opener for the slow-clock OpenCode Go model-limits reader (`golimits::DEFAULT_POLL_S`). Bound to `Curl` in
    /// `Pass::new` and left `None` in `Pass::with_opener` so credential-only probe tests see only credential requests.
    golimits_opener: Option<Arc<Mutex<Box<dyn Opener>>>>,
    worker: Option<Worker>,
    /// Test override for the in-flight probe cap in seconds (`None` uses [`INFLIGHT_CAP_S`]).
    pub inflight_cap_s: Option<Arc<std::sync::atomic::AtomicU64>>,
}

/// What one pass answers: the record it wrote and what the walls stated, None while `vendorread.enabled` is off.
type Ticked = Result<Option<(Value, Vec<String>)>, String>;

/// The one probe in flight (agentcost.rs `Pass`'s worker, the clock's other off-thread pass): when it started, by the
/// clock's instant and the wall's, and the thread whose join is its answer.
struct Worker { started: Instant, since: f64, thread: std::thread::JoinHandle<Ticked> }

/// The pass's line in duty 5's book.
pub const PASS_DOC: &str = "the vendor meter's pass: each credential's vendor meter read into the vendor-usage record (OpenCode Go, \
                            Z.ai; antigravity off by owner policy), and the OpenCode Go walls it reads stated on the usage-stated \
                            ledger, on one worker thread off duty 5's clock";

/// Whether an account of the Go plan is configured among `creds`.
pub(crate) fn go_account(creds: &[Cred]) -> bool { creds.iter().any(|c| c.provider == GO) }

/// One pass at `now` over `opener`: the worker's whole job.
fn tick_with(root: &Path, opener: &dyn Opener, golimits_opener: Option<&dyn Opener>, now: f64) -> Ticked {
    let s = Settings::load(root)?;
    if s.meter_off("vendorread.enabled").is_some() { return Ok(None); }
    let creds = credentials(root, &s);
    let prev = load(root, &s).ok().flatten();
    let rec = with_pace(read_once(&creds, now, opener, &s), prev.as_ref(), &s, now);
    write_record(root, &s, &rec)?;
    let walls = state_walls(root, &s, &rec, &creds, now);
    // The Go plan's model list is asked for only where an account of that plan is configured: the same credentials the
    // plan's usage call reads.
    if let Some(go_opener) = golimits_opener.filter(|_| go_account(&creds)) {
        let _ = crate::golimits::tick(root, &s, now, go_opener);
    }
    Ok(Some((rec, walls)))
}

impl Pass {
    /// The pass over the vendors themselves (`Curl`), including the slow-clock `golimits` tick.
    pub fn new(root: &Path) -> Pass {
        let mut pass = Self::with_opener(root, Box::new(Curl));
        pass.golimits_opener = Some(Arc::new(Mutex::new(Box::new(Curl))));
        pass
    }
    /// The pass over `opener` (a test's recorded answers for credential probes).
    pub fn with_opener(root: &Path, opener: Box<dyn Opener>) -> Pass {
        Pass { root: root.to_path_buf(), opener: Arc::new(Mutex::new(opener)), golimits_opener: None, worker: None, inflight_cap_s: None }
    }

    pub fn first_in(_root: &Path) -> Duration {
        fleetd_infra::time::safe_duration_secs(90.0)
    }

    /// One pass at `now` on the calling thread: the record it wrote and what the walls stated, or why it could not run.
    /// Off (`vendorread.enabled`), nothing is read or written. The clock never calls this; its worker does the same.
    pub fn tick(&self, now: f64) -> Ticked {
        let opener = self.opener.lock().unwrap_or_else(|e| e.into_inner());
        let go_guard = self.golimits_opener.as_ref().map(|g| g.lock().unwrap_or_else(|e| e.into_inner()));
        tick_with(&self.root, opener.as_ref(), go_guard.as_deref().map(Box::as_ref), now)
    }

    /// Start the one worker.
    fn start(&mut self, now: f64) -> Result<(), String> {
        let (root, opener, go_opener) = (self.root.clone(), Arc::clone(&self.opener), self.golimits_opener.clone());
        let thread = std::thread::Builder::new().name("vendor-usage".into())
            .spawn(move || {
                let opener = opener.lock().unwrap_or_else(|e| e.into_inner());
                let go_guard = go_opener.as_ref().map(|g| g.lock().unwrap_or_else(|e| e.into_inner()));
                fleetd_infra::dutyio::fold("vendor-usage", || tick_with(&root, opener.as_ref(), go_guard.as_deref().map(Box::as_ref), now))
            })
            .map_err(|e| format!("the vendor probe's worker did not start: {e}"))?;
        self.worker = Some(Worker { started: Instant::now(), since: now, thread });
        Ok(())
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = Settings::load(&self.root).unwrap_or_else(|_| Settings::empty());
        let poll = fleetd_infra::time::safe_duration_secs(600.0);
        let look = fleetd_infra::time::safe_duration_secs(20.0).min(poll);
        if let Some(w) = self.worker.as_ref().filter(|w| !w.thread.is_finished()) {
            ctx.wake_in(look);
            let cap = self.inflight_cap_s.as_ref().map_or(INFLIGHT_CAP_S, |a| a.load(std::sync::atomic::Ordering::Relaxed) as f64);
            let age = w.started.elapsed().as_secs_f64();
            if age > cap {
                return Outcome::Failed(format!(
                    "the vendor probe started at {:.0} is still running after {age:.0} s, past \
                     the {cap} s inflight cap; no second probe starts while it runs", w.since));
            }
            return Outcome::Unchanged;
        }
        if let Some(w) = self.worker.take() {
            ctx.wake_in(poll.saturating_sub(w.started.elapsed()).max(Duration::from_secs(1)));
            return match w.thread.join().unwrap_or_else(|_| Err("the vendor probe panicked".into())) {
                Ok(None) => Outcome::Unchanged,
                Ok(Some((_, said))) => { if !said.is_empty() { ctx.emit("vendor-walls", GO, json!({"said": said})); } Outcome::Changed }
                Err(why) => Outcome::Failed(why),
            };
        }
        if s.meter_off("vendorread.enabled").is_some() { ctx.wake_in(poll); return Outcome::Unchanged; }
        match self.start(now) {
            Ok(()) => { ctx.wake_in(look); Outcome::Unchanged }
            Err(why) => { ctx.wake_in(poll); Outcome::Failed(why) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: secret: a new install calls an outside address nobody asked for
    #[test]
    fn the_go_model_list_is_asked_only_where_a_go_account_is_configured() {
        let root = std::env::temp_dir().join(format!("g5-go-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let vendor = |_: &Request<'_>| -> Result<(u16, Vec<u8>), String> { Err("URLError".into()) };
        let list = move |req: &Request<'_>| -> Result<(u16, Vec<u8>), String> {
            seen.lock().unwrap().push(req.url.to_owned());
            Err("URLError".into())
        };
        tick_with(&root, &vendor, Some(&list), 1.0).unwrap();
        assert!(asked.lock().unwrap().is_empty(), "{asked:?}");
        let card = root.join("providers").join(GO);
        std::fs::create_dir_all(&card).unwrap();
        std::fs::write(card.join(PROVIDER_KEY), "made-up-key").unwrap();
        tick_with(&root, &vendor, Some(&list), 2.0).unwrap();
        assert_eq!(*asked.lock().unwrap(), [crate::golimits::GO_MODELS]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn curl_config_does_not_follow_redirects() {
        let req = Request { url: GO_API, timeout_s: 20.0, headers: Vec::new() };
        assert!(!curl_config(&req).lines().any(|line| line == "location"), "a vendor response must not pick a new destination");
    }

    /// The key rides curl's stdin config as one quoted header, the empty User-Agent is sent as `User-Agent;`, and a
    /// quote or backslash in a value cannot end the string early.
    #[test]
    fn curl_config_carries_the_request_and_the_empty_user_agent() {
        let req = Request { url: "https://opencode.ai/zen/go/v1/usage", timeout_s: 20.0,
                            headers: vec![("Authorization", "Bearer oc_sk_made\"up\\key".into()), ("User-Agent", String::new())] };
        let config = curl_config(&req);
        assert_eq!(config, "url = \"https://opencode.ai/zen/go/v1/usage\"\nmax-time = 20\nsilent\n\
                            write-out = \"\\n%{http_code}\"\nheader = \"Authorization: Bearer oc_sk_made\\\"up\\\\key\"\n\
                            header = \"User-Agent;\"\n");
        assert_eq!(format!("{:?}", Secret::new("oc_sk_made-up-key-0000ZZZZ")), "Secret(oc_sk_…ZZZZ)");
    }
}
