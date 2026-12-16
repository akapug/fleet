//! Duty 1 sidecar proxy-usage meter and minutes fold (gen3 `fleetd/proxyusagepass.py`, `fleetd/proxyusage.py`,
//! `cli_capacity_board.rs`, hotfix `040cc561421c` / task/13431).

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_no_follow, LockGuard};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const V: i64 = 1;
const LEDGER: &str = "proxy-usage.jsonl";
/// Rows the meter popped from a sidecar but could not append yet (lock refused or ledger write failed): kept here and
/// drained by the next pass under the ledger lock, never dropped.
const PENDING: &str = "proxy-usage.pending.jsonl";
const GATE_HEADER: &str = "X-Fleet-Keygate";
const FILE_READ_MAX: u64 = 4 * 1024 * 1024;
const HTTP_MAX_BYTES: usize = 16 * 1024 * 1024;
const SEAT_CACHE_MAX: usize = 512;
const CONFIG_CACHE_MAX: usize = 128;
const AUTH_CACHE_MAX: usize = 512;

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let st = fs::symlink_metadata(path).ok()?;
    st.file_type().is_file().then_some((
        st.dev(),
        st.ino(),
        st.size(),
        st.mtime(),
        st.mtime_nsec(),
        st.ctime(),
        st.ctime_nsec(),
    ))
}

#[derive(Clone)]
struct SeatSnap {
    directory: Option<String>,
    proxy_dir: Option<String>,
    harness: Option<String>,
    family: Option<String>,
}

#[derive(Clone)]
struct ConfigSnap {
    port: Result<String, String>,
    auth_dir: Result<String, String>,
}

type AuthFileResult = Result<(String, String), String>;
type SeatCacheVal = Option<(String, SeatSnap)>;

#[derive(Default)]
struct MeterCache {
    settings: Option<(PathBuf, FileStamp, MeterSettings)>,
    seats: HashMap<PathBuf, (FileStamp, SeatCacheVal)>,
    configs: HashMap<PathBuf, (FileStamp, ConfigSnap)>,
    auth_files: HashMap<PathBuf, (FileStamp, AuthFileResult)>,
}

static METER_CACHE: OnceLock<Mutex<MeterCache>> = OnceLock::new();

fn meter_cache() -> &'static Mutex<MeterCache> {
    METER_CACHE.get_or_init(Default::default)
}

pub(crate) struct ProxyUsageCacheCensus {
    pub seats: usize,
    pub seats_bound: usize,
    pub seats_bytes: u64,
    pub configs: usize,
    pub configs_bound: usize,
    pub configs_bytes: u64,
    pub auth_files: usize,
    pub auth_bound: usize,
    pub auth_bytes: u64,
}

/// Process-wide heap census snapshot for `proxyusage`'s bounded stat-keyed file caches.
pub(crate) fn proxy_usage_cache_census() -> ProxyUsageCacheCensus {
    let Some(lock) = METER_CACHE.get() else {
        return ProxyUsageCacheCensus {
            seats: 0,
            seats_bound: SEAT_CACHE_MAX,
            seats_bytes: 0,
            configs: 0,
            configs_bound: CONFIG_CACHE_MAX,
            configs_bytes: 0,
            auth_files: 0,
            auth_bound: AUTH_CACHE_MAX,
            auth_bytes: 0,
        };
    };
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let seats_bytes = (guard.seats.len() as u64).saturating_mul(256);
    let configs_bytes = (guard.configs.len() as u64).saturating_mul(192);
    let auth_bytes = (guard.auth_files.len() as u64).saturating_mul(192);
    ProxyUsageCacheCensus {
        seats: guard.seats.len(),
        seats_bound: SEAT_CACHE_MAX,
        seats_bytes,
        configs: guard.configs.len(),
        configs_bound: CONFIG_CACHE_MAX,
        configs_bytes,
        auth_files: guard.auth_files.len(),
        auth_bound: AUTH_CACHE_MAX,
        auth_bytes,
    }
}

const KEEP: &[&str] = &[
    "timestamp", "latency_ms", "source", "auth_index", "failed", "generate", "provider",
    "executor_type", "model", "alias", "endpoint", "auth_type", "request_id",
    "reasoning_effort", "service_tier", "token_breakdown",
];
const MORPH_EVAL_READS: &[&str] = &["ttft_ms", "stream", "response_model", "session_id", "user_agent", "tokens", "fail", "response_headers"];

#[derive(Clone)]
struct MeterSettings {
    management_path: String,
    pop_count: usize,
    max_pages: usize,
    secret_file: String,
    timeout_s: f64,
    meter_every_s: u64,
}

impl Default for MeterSettings {
    fn default() -> Self {
        Self { management_path: "/v0/management/usage-queue".into(), pop_count: 500, max_pages: 200, secret_file: "mgmt.token".into(), timeout_s: 2.0, meter_every_s: 60 }
    }
}

fn load_settings(global: &Path) -> MeterSettings {
    let path = global.join(crate::settings::SETTINGS_FILE);
    let stamp = file_stamp(&path);
    if let Some(st) = stamp {
        let guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cp, cst, cs)) = &guard.settings {
            if *cp == path && *cst == st {
                return cs.clone();
            }
        }
    }
    let mut out = MeterSettings::default();
    let Ok((bytes, _)) = read_no_follow(&path, FILE_READ_MAX, false) else { return out };
    let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(&bytes) else { return out };
    if let Some(s) = m.get("proxyusage.management_path").and_then(Value::as_str).filter(|s| !s.is_empty()) { out.management_path = s.to_owned(); }
    if let Some(n) = m.get("proxyusage.pop_count").and_then(Value::as_u64).filter(|&n| n > 0) { out.pop_count = (n as usize).min(100_000); }
    if let Some(n) = m.get("proxyusage.max_pages").and_then(Value::as_u64).filter(|&n| n > 0) { out.max_pages = (n as usize).min(100_000); }
    if let Some(s) = m.get("proxyusage.secret_file").and_then(Value::as_str).filter(|s| !s.is_empty()) { out.secret_file = s.to_owned(); }
    if let Some(n) = m.get("proxyusage.timeout_s").and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0) { out.timeout_s = n.clamp(0.1, 60.0); }
    if let Some(n) = m.get("proxyusage.meter_every_s").and_then(Value::as_u64) { out.meter_every_s = n.min(86_400); }
    if let Some(st) = stamp {
        if file_stamp(&path) == Some(st) {
            let mut guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.settings = Some((path, st, out.clone()));
        }
    }
    out
}

fn now_epoch_f64() -> f64 {
    UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or_else(|| {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
    })
}

fn parse_top_scalar(text: &str, key: &str) -> Result<String, String> {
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

fn read_config_snap(config_path: &Path) -> ConfigSnap {
    let stamp = file_stamp(config_path);
    if let Some(st) = stamp {
        let guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cst, snap)) = guard.configs.get(config_path) {
            if *cst == st {
                return snap.clone();
            }
        }
    }
    let snap = match read_no_follow(config_path, FILE_READ_MAX, false) {
        Err(e) => {
            let msg = format!("config unreadable: {e}");
            ConfigSnap { port: Err(msg.clone()), auth_dir: Err(msg) }
        }
        Ok((bytes, _)) => match String::from_utf8(bytes) {
            Err(_) => {
                let msg = "config unreadable: non-utf8".to_owned();
                ConfigSnap { port: Err(msg.clone()), auth_dir: Err(msg) }
            }
            Ok(text) => ConfigSnap {
                port: parse_top_scalar(&text, "port"),
                auth_dir: parse_top_scalar(&text, "auth-dir"),
            },
        },
    };
    if let Some(st) = stamp {
        if file_stamp(config_path) == Some(st) {
            let mut guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
            if guard.configs.len() >= CONFIG_CACHE_MAX && !guard.configs.contains_key(config_path) {
                guard.configs.clear();
            }
            guard.configs.insert(config_path.to_path_buf(), (st, snap.clone()));
        }
    }
    snap
}

fn read_auth_file_cached(p: &Path, name: &str) -> Result<(String, String), String> {
    let stamp = file_stamp(p);
    if let Some(st) = stamp {
        let guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cst, res)) = guard.auth_files.get(p) {
            if *cst == st {
                return res.clone();
            }
        }
    }
    let res = (|| {
        let (bytes, _) = read_no_follow(p, FILE_READ_MAX, false).map_err(|_| format!("{name}: unreadable"))?;
        let Value::Object(obj) = fleetd_infra::json::decode::<Value>(&bytes).map_err(|_| format!("{name}: not object"))? else {
            return Err(format!("{name}: not object"));
        };
        let (Some(kind), Some(email)) = (
            obj.get("type").and_then(Value::as_str).filter(|s| !s.trim().is_empty()),
            obj.get("email").and_then(Value::as_str).filter(|s| !s.is_empty()),
        ) else {
            return Err(format!("{name}: missing type/email"));
        };
        let abs = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let idx = sha256_hex(format!("{}:{}", kind.trim().to_ascii_lowercase(), abs.display()).as_bytes())[..16].to_owned();
        Ok((idx, email.to_owned()))
    })();
    if let Some(st) = stamp {
        if file_stamp(p) == Some(st) {
            let mut guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
            if guard.auth_files.len() >= AUTH_CACHE_MAX && !guard.auth_files.contains_key(p) {
                guard.auth_files.clear();
            }
            guard.auth_files.insert(p.to_path_buf(), (st, res.clone()));
        }
    }
    res
}

fn pool_accounts(cfg: &ConfigSnap) -> (HashMap<String, String>, Vec<String>) {
    let (mut accounts, mut faults) = (HashMap::new(), Vec::new());
    let auth_dir = match &cfg.auth_dir {
        Ok(v) if !v.is_empty() => v.as_str(),
        _ => { faults.push("auth-dir undeclared".into()); return (accounts, faults); }
    };
    let entries = match fs::read_dir(auth_dir) {
        Ok(rd) => rd,
        Err(e) => { faults.push(format!("auth-dir unreadable: {e}")); return (accounts, faults); }
    };
    let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with('.') && n.ends_with(".json")).collect();
    names.sort();
    for name in names {
        let p = Path::new(auth_dir).join(&name);
        match read_auth_file_cached(&p, &name) {
            Ok((idx, email)) => { accounts.insert(idx, email); }
            Err(fault) => faults.push(fault),
        }
    }
    (accounts, faults)
}

fn curate(record: &Value, accounts: &HashMap<String, String>) -> Option<Map<String, Value>> {
    let obj = record.as_object()?;
    let mut kept = Map::new();
    for &key in KEEP { if let Some(v) = obj.get(key) { kept.insert(key.to_owned(), v.clone()); } }
    if let Some(src) = kept.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned) {
        let label = match obj.get("auth_index").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(idx) if accounts.get(idx).map(String::as_str) == Some(src.as_str()) => src,
            _ => format!("cred:{}", &sha256_hex(src.as_bytes())[..8]),
        };
        kept.insert("source".into(), Value::String(label));
    }
    for &key in MORPH_EVAL_READS {
        let Some(v) = obj.get(key) else { continue };
        let chosen = match key {
            "fail" => v.as_object().and_then(|m| {
                let mut f = Map::new();
                if let Some(sc) = m.get("status_code") { f.insert("status_code".into(), sc.clone()); }
                if let Some(b) = m.get("body").and_then(Value::as_str).filter(|s| !s.is_empty()) { f.insert("body".into(), Value::String(b.chars().take(512).collect())); }
                (!f.is_empty()).then_some(Value::Object(f))
            }),
            "response_headers" => v.as_object().and_then(|m| {
                let h: Map<String, Value> = m.iter().filter(|(k, _)| k.eq_ignore_ascii_case("retry-after") || k.eq_ignore_ascii_case(GATE_HEADER)).map(|(k, v)| (k.clone(), v.clone())).collect();
                (!h.is_empty()).then_some(Value::Object(h))
            }),
            _ => Some(v.clone()),
        };
        if let Some(val) = chosen { kept.insert(key.to_owned(), val); }
    }
    Some(kept)
}

fn route_tag(v: Option<&Value>) -> &str {
    match v.and_then(Value::as_str) {
        Some(s) if !s.is_empty() && s.len() <= 200 && !s.contains("://") && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:/+()-".contains(&b)) => s,
        _ => "",
    }
}

/// Build one proxy-usage `request` ledger row: `at` is clamped `<= ts` while preserving raw `timestamp`.
pub fn request_event(family: &str, seat: &str, pid: Option<u32>, port: Option<u16>, record: &Value, ts: f64, accounts: &HashMap<String, String>) -> Option<Value> {
    let kept = curate(record, accounts)?;
    let rid = kept.get("request_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(|| {
        sha256_hex(&fleetd_infra::json::encode(&Value::Object(kept.clone())).unwrap_or_default())[..16].to_owned()
    });
    let id = format!("{seat}:{}:{rid}", pid.map(|p| p.to_string()).unwrap_or_else(|| "None".into()));
    let raw_at = kept.get("timestamp").and_then(Value::as_str).map(str::trim)
        .and_then(|raw| UtcTimestamp::parse_rfc3339(raw).or_else(|| UtcTimestamp::parse_iso_utc(raw)))
        .map(UtcTimestamp::as_unix_f64);
    let at = raw_at.map(|a| if a > ts { ts } else { a });
    let obj = record.as_object()?;
    let (alias, model, provider) = (route_tag(obj.get("alias")), route_tag(obj.get("model")), route_tag(obj.get("provider")));
    let route = if !alias.is_empty() { alias } else if !model.is_empty() { model } else { "UNKNOWN" };
    let route_ev = if !alias.is_empty() { "alias" } else if !model.is_empty() { "model" } else { "missing" };
    let upstream = if !provider.is_empty() && !model.is_empty() { format!("{provider}/{model}") } else { "UNKNOWN".into() };
    let origin = match obj.get("failed").and_then(Value::as_bool) {
        Some(false) => "none",
        Some(true) => {
            let f = obj.get("fail").and_then(Value::as_object);
            let fo = f.and_then(|m| m.get("origin")).and_then(Value::as_str);
            let fc = f.and_then(|m| m.get("code")).and_then(Value::as_str);
            let fb = f.and_then(|m| m.get("body")).and_then(Value::as_str).unwrap_or("");
            if obj.get("response_headers").and_then(Value::as_object).is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case(GATE_HEADER))) { "limiter" }
            else if fo == Some("local") || fc == Some("stream_truncated") || fb.contains("refusal_origin_v1=local") { "local" }
            else if fo == Some("upstream") { "upstream" } else { "UNKNOWN" }
        }
        None => "UNKNOWN",
    };
    let mut row = Map::new();
    for (k, v) in [("v", json!(V)), ("id", json!(id)), ("kind", json!("request")), ("ts", json!(ts)), ("seat", json!(seat)), ("family", json!(family)), ("pid", json!(pid)), ("port", json!(port)), ("at", json!(at))] {
        row.insert(k.into(), v);
    }
    for (k, v) in kept { row.insert(k, v); }
    for (k, v) in [("route", json!(route)), ("route_evidence", json!(route_ev)), ("upstream", json!(upstream)), ("failure_origin", json!(origin)), ("attribution_complete", json!(route != "UNKNOWN" && upstream != "UNKNOWN" && origin != "UNKNOWN"))] {
        row.insert(k.into(), v);
    }
    Some(Value::Object(row))
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, String> {
    let (mut out, mut pos) = (Vec::new(), 0);
    loop {
        let rel = body[pos..].windows(2).position(|w| w == b"\r\n").ok_or("malformed chunked response")?;
        let sz = usize::from_str_radix(std::str::from_utf8(&body[pos..pos + rel]).map_err(|_| "bad chunk")?.split(';').next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk size")?;
        pos = pos.checked_add(rel).and_then(|n| n.checked_add(2)).ok_or("chunk offset overflow")?;
        if sz == 0 { break; }
        let data_end = pos.checked_add(sz).ok_or("chunk size overflow")?;
        let next = data_end.checked_add(2).ok_or("chunk size overflow")?;
        if next > body.len() || &body[data_end..next] != b"\r\n" { return Err("truncated chunk".into()); }
        if out.len().checked_add(sz).is_none_or(|n| n > HTTP_MAX_BYTES) { return Err("chunked response too large".into()); }
        out.extend_from_slice(&body[pos..data_end]);
        pos = next;
    }
    Ok(out)
}

fn valid_secret_filename(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

fn http_pop(port: u16, path: &str, count: usize, secret: &str, timeout: Duration) -> Result<Vec<Value>, String> {
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid management path".into());
    }
    if secret.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err("invalid management secret".into());
    }
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("management call failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("GET {path}?count={count} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Management-Key: {secret}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("management call failed: {e}"))?;
    let mut raw = Vec::new();
    stream.take((HTTP_MAX_BYTES as u64).saturating_add(1)).read_to_end(&mut raw).map_err(|e| format!("management call failed: {e}"))?;
    if raw.len() > HTTP_MAX_BYTES {
        return Err("management response too large".into());
    }
    let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("management response missing headers")?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let code: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    if code == 404 { return Err("management routes not enabled (HTTP 404)".into()); }
    if code == 401 { return Err("management key refused (HTTP 401)".into()); }
    if code != 200 { return Err(format!("HTTP {code}")); }
    let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let body = if chunked { decode_chunked(&raw[sep + 4..])? } else { raw[sep + 4..].to_vec() };
    let parsed: Value = fleetd_infra::json::decode(&body).map_err(|_| "management response is not JSON".to_owned())?;
    parsed.as_array().cloned().ok_or_else(|| "management response is not a list".to_owned())
}

fn read_seat_snap_cached(path: &Path, name: &str) -> Option<(String, SeatSnap)> {
    let stamp = file_stamp(path);
    if let Some(st) = stamp {
        let guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cst, cached)) = guard.seats.get(path) {
            if *cst == st {
                return cached.clone();
            }
        }
    }
    let parsed = read_no_follow(path, FILE_READ_MAX, false)
        .ok()
        .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .map(|doc| {
            let opt_str = |k: &str| doc.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let seat = opt_str("seat").unwrap_or_else(|| name.trim_end_matches(".json").to_owned());
            (
                seat,
                SeatSnap {
                    directory: opt_str("directory"),
                    proxy_dir: opt_str("proxy_dir"),
                    harness: opt_str("harness"),
                    family: opt_str("family"),
                },
            )
        });
    if let Some(st) = stamp {
        if file_stamp(path) == Some(st) {
            let mut guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
            if guard.seats.len() >= SEAT_CACHE_MAX && !guard.seats.contains_key(path) {
                guard.seats.clear();
            }
            guard.seats.insert(path.to_path_buf(), (st, parsed.clone()));
        }
    }
    parsed
}

fn sidecars(global: &Path, state_root: &Path) -> Vec<(String, String, PathBuf)> {
    let mut seats: BTreeMap<String, SeatSnap> = BTreeMap::new();
    for dir in [global.join("seats"), state_root.join("seats")] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !name.ends_with(".json") { continue; }
            let Some((seat, snap)) = read_seat_snap_cached(&entry.path(), &name) else { continue };
            seats.insert(seat, snap);
        }
    }
    let seats_root = global.join("seats");
    let mut by_dir: HashMap<PathBuf, (String, String, PathBuf, bool)> = HashMap::new();
    for (seat, rec) in seats {
        // A record without its own `directory` names `<seats>/<seat>`, and a name that is no seat name (`..`, a `/`) names
        // no folder there: the record is skipped, never joined (fleetd_seats::record::seat_dir).
        let own_dir = match rec.directory.as_deref() {
            Some(d) => PathBuf::from(d),
            None => match fleetd_seats::record::seat_dir(&seats_root, &seat) {
                Ok(d) => d,
                Err(_) => continue,
            },
        };
        let proxy_dir = rec.proxy_dir.as_deref().map(PathBuf::from).unwrap_or_else(|| own_dir.clone());
        let cfg_path = proxy_dir.join("config.yaml");
        if !cfg_path.is_file() { continue; }
        let is_proxy = rec.harness.as_deref() == Some("claude-proxy") || rec.proxy_dir.is_some();
        if !is_proxy {
            let alive = read_config_snap(&cfg_path).port.ok().and_then(|s| s.parse::<u16>().ok())
                .is_some_and(|p| TcpStream::connect_timeout(&([127, 0, 0, 1], p).into(), Duration::from_millis(200)).is_ok());
            if !alive { continue; }
        }
        let family = rec.family.as_deref().unwrap_or(&seat).to_owned();
        let (real, own_real) = (fs::canonicalize(&proxy_dir).unwrap_or_else(|_| proxy_dir.clone()), fs::canonicalize(&own_dir).unwrap_or(own_dir));
        let is_own = real == own_real;
        if by_dir.get(&real).is_none_or(|h| is_own && !h.3) { by_dir.insert(real, (family, seat, proxy_dir, is_own)); }
    }
    let mut out: Vec<(String, String, PathBuf)> = by_dir.into_values().map(|(f, s, d, _)| (f, s, d)).collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

pub(crate) struct ProxyUsageMeter { global: PathBuf, state_root: PathBuf }

/// Append rows to the pending spool under its own short lock; true when every line was written.
fn append_pending(path: &Path, lock: &Path, lines: &[Vec<u8>]) -> bool {
    if lines.is_empty() { return true; }
    let Ok(_g) = LockGuard::exclusive_until(lock, Instant::now() + Duration::from_secs(2), Duration::from_millis(10)) else { return false; };
    let Ok(mut fh) = open_no_follow(path, OpenOptions::new().create(true).append(true), false) else { return false; };
    let mut ok = true;
    for line in lines {
        let mut b = line.clone();
        b.push(b'\n');
        if fh.write_all(&b).is_err() { ok = false; break; }
    }
    let _ = fh.flush();
    ok
}

/// Replace the pending spool with exactly `lines` (empty removes it) under its own short lock, atomically.
fn replace_pending(path: &Path, lock: &Path, lines: &[Vec<u8>]) -> bool {
    let Ok(_g) = LockGuard::exclusive_until(lock, Instant::now() + Duration::from_secs(2), Duration::from_millis(10)) else { return false; };
    if lines.is_empty() {
        let _ = fs::remove_file(path);
        return true;
    }
    let mut text: Vec<u8> = Vec::new();
    for line in lines { text.extend_from_slice(line); text.push(b'\n'); }
    fleetd_infra::fs::replace_atomic(path, &text, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).is_ok()
}

/// Append one read marker row to the ledger (best effort; no lock: an open-failure path only).
fn write_marker(ledger_path: &Path, marker: &Value) -> bool {
    let Ok(mut fh) = open_no_follow(ledger_path, OpenOptions::new().create(true).append(true), false) else { return false };
    if let Ok(mut b) = fleetd_infra::json::encode(marker) { b.push(b'\n'); let _ = fh.write_all(&b); }
    let _ = fh.flush();
    true
}

fn read_pending(path: &Path) -> Vec<Vec<u8>> {
    let Ok((raw, _)) = read_no_follow(path, u64::MAX, false) else { return Vec::new() };
    raw.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| l.to_vec()).collect()
}

impl ProxyUsageMeter {
    pub(crate) fn new(global: PathBuf, state_root: PathBuf) -> Self { Self { global, state_root } }

    pub(crate) fn run_pass(&self, now: f64) -> usize {
        let t0 = Instant::now();
        let s = load_settings(&self.global);
        let (ledger_path, lock_path) = (self.global.join(LEDGER), self.global.join(format!("{LEDGER}.lock")));
        let timeout = fleetd_infra::time::safe_duration_secs(s.timeout_s);
        let mut total_persisted = 0usize;
        for (family, seat, dir) in sidecars(&self.global, &self.state_root) {
            let cfg_path = dir.join("config.yaml");
            let cfg = read_config_snap(&cfg_path);
            let (accounts, faults) = pool_accounts(&cfg);
            let port = cfg.port.ok().and_then(|v| v.parse::<u16>().ok());
            let (mut status, mut reason, records): (&str, Option<String>, Vec<Value>) = match port {
                None => ("UNREADABLE", Some("config names no port".into()), Vec::new()),
                Some(_) if !valid_secret_filename(&s.secret_file) => {
                    ("UNREADABLE", Some("management secret filename invalid".into()), Vec::new())
                }
                Some(p) => match read_no_follow(&dir.join(&s.secret_file), FILE_READ_MAX, false) {
                    Err(e) => ("UNREADABLE", Some(format!("management secret unreadable ({e})")), Vec::new()),
                    Ok((bytes, _)) => {
                        let secret = String::from_utf8_lossy(&bytes).trim().to_owned();
                        let (mut drained, mut err_msg) = (Vec::new(), None);
                        for _ in 0..s.max_pages {
                            match http_pop(p, &s.management_path, s.pop_count, &secret, timeout) {
                                Ok(page) => { let short = page.len() < s.pop_count; drained.extend(page); if short { break; } }
                                Err(why) => { err_msg = Some(why); break; }
                            }
                        }
                        match err_msg { Some(why) => ("UNREADABLE", Some(why), drained), None => ("READ", None, drained) }
                    }
                },
            };
            // Each seat's rows carry the clock its drain ended at, never pass start across serial drains (040cc561421c).
            let seat_ts = now + t0.elapsed().as_secs_f64();
            let (mut events, mut unresolved) = (Vec::new(), 0usize);
            for rec in &records {
                if let Some(ev) = request_event(&family, &seat, None, port, rec, seat_ts, &accounts) {
                    if rec.get("auth_index").and_then(Value::as_str).is_some_and(|x| !x.is_empty())
                        && rec.get("source").and_then(Value::as_str).is_some_and(|x| !x.is_empty())
                        && ev.get("source") != rec.get("source")
                    { unresolved += 1; }
                    events.push(ev);
                }
            }
            let unattr = events.iter().filter(|e| e.get("attribution_complete") != Some(&Value::Bool(true))).count();
            let pool = json!({"admitted": accounts.len(), "faults": faults, "unresolved": unresolved});
            let pending_path = self.global.join(PENDING);
            let pending_lock = self.global.join(format!("{PENDING}.lock"));
            let ev_lines: Vec<Vec<u8>> = events.iter().filter_map(|ev| fleetd_infra::json::encode(ev).ok()).collect();
            let marker = |status: &str, reason: &Option<String>, persisted: usize, parked: usize| -> Value {
                json!({"v": V, "id": format!("read:{seat}:{seat_ts}"), "kind": "read", "ts": seat_ts, "seat": seat, "family": family,
                       "pid": Value::Null, "port": port, "status": status, "reason": reason, "records": events.len(),
                       "persisted": persisted, "parked": parked, "pool": pool.clone(), "unattributed_requests": unattr})
            };
            match LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(5), Duration::from_millis(10)) {
                Ok(_guard) => {
                    // Spooled rows from an earlier refused pass go first, then this pass's rows, all under the ledger lock.
                    let spooled = read_pending(&pending_path);
                    let spooled_n = spooled.len();
                    let mut lines = spooled;
                    lines.extend(ev_lines.iter().cloned());
                    let opened = open_no_follow(&ledger_path, OpenOptions::new().create(true).append(true), false);
                    let mut persisted = 0usize;
                    let mut open_err: Option<String> = None;
                    if let Ok(mut fh) = opened {
                        for line in &lines {
                            let mut b = line.clone();
                            b.push(b'\n');
                            if fh.write_all(&b).is_ok() { persisted += 1; } else { break; }
                        }
                        if persisted < lines.len() {
                            open_err = Some(format!("ledger refused {} of {} row(s)", lines.len() - persisted, lines.len()));
                        }
                        let refused = lines.len() - persisted;
                        let mut parked = 0usize;
                        if refused > 0 {
                            if replace_pending(&pending_path, &pending_lock, &lines[persisted..]) { parked = refused; }
                        } else if spooled_n > 0 {
                            let _ = replace_pending(&pending_path, &pending_lock, &[]);
                        }
                        let mine = persisted.saturating_sub(spooled_n).min(events.len());
                        if mine < events.len() || spooled_n > 0 {
                            if mine < events.len() { status = "FAILED-PERSIST"; }
                            if let Some(e) = &open_err {
                                reason = Some(format!("{e} of its seat's read; parked {} in {} for the next pass{}", parked, PENDING,
                                    if parked == 0 && refused > 0 { "; NOT parked: rows lost" } else { "" }));
                            }
                        }
                        let m = marker(status, &reason, mine, parked);
                        if let Ok(mut b) = fleetd_infra::json::encode(&m) { b.push(b'\n'); let _ = fh.write_all(&b); }
                        let _ = fh.flush();
                        total_persisted += mine;
                    } else {
                        let e = opened.err().map(|e| e.to_string()).unwrap_or_default();
                        // Ledger could not be opened: keep the spool intact at its head and park this pass's rows after it.
                        let mut all = read_pending(&pending_path);
                        all.extend(ev_lines.iter().cloned());
                        let parked = if replace_pending(&pending_path, &pending_lock, &all) { events.len() } else { 0 };
                        let why = Some(format!("ledger open failed ({e}); parked {} record(s) in {}{}", events.len(), PENDING,
                            if parked == 0 && !events.is_empty() { "; NOT parked: rows lost" } else { "" }));
                        let m = marker("FAILED-PERSIST", &why, 0, parked);
                        let _ = write_marker(&ledger_path, &m);
                    }
                }
                Err(e) => {
                    // Lock refused (a trim or another writer held it past the wait): park the popped rows and a read
                    // marker saying so; the next pass drains them under the lock. Rows are never dropped.
                    let reason = Some(format!("ledger lock refused ({e}); {} record(s) {}",
                        events.len(), format_args!("will park in {} for the next pass", PENDING)));
                    let m = marker("FAILED-PERSIST", &reason, 0, events.len());
                    let mut to_park = ev_lines.clone();
                    if let Ok(b) = fleetd_infra::json::encode(&m) { to_park.push(b); }
                    let ok = append_pending(&pending_path, &pending_lock, &to_park);
                    if !ok && !events.is_empty() {
                        eprintln!("proxy-usage: ledger lock refused ({e}) and parking failed: {} record(s) lost", events.len());
                    }
                }
            }
        }
        total_persisted
    }
}

pub(crate) struct ProxyUsageTicker { stop: Arc<(Mutex<bool>, Condvar)>, thread: Mutex<Option<thread::JoinHandle<()>>> }

impl ProxyUsageTicker {
    pub(crate) fn start(meter: Arc<ProxyUsageMeter>, global: PathBuf) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new().name("fleetd-proxy-usage".into()).spawn(move || {
            let first = load_settings(&global).meter_every_s;
            let mut delay = Duration::from_secs(if first > 0 { first } else { 60 });
            loop {
                let (lock, cv) = &*stop_bg;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard { break; }
                let (guard, _) = cv.wait_timeout(guard, delay).unwrap_or_else(|e| e.into_inner());
                if *guard { break; }
                drop(guard);
                let s = load_settings(&global);
                if s.meter_every_s > 0 {
                    let _ = meter.run_pass(now_epoch_f64());
                    delay = Duration::from_secs(s.meter_every_s);
                } else { delay = Duration::from_secs(60); }
            }
        }).ok();
        Self { stop, thread: Mutex::new(handle) }
    }

    pub(crate) fn stop(&self) {
        let (lock, cv) = &*self.stop;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() { let _ = h.join(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufWriter, Seek, SeekFrom};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A record naming no directory of its own reads at `<global>/seats/<seat>`; a record whose seat is `..` names no
    /// folder there and is skipped, so the global tree's own config.yaml is never read as that seat's sidecar.
    #[test]
    fn a_record_named_dotdot_names_no_sidecar_folder() {
        let global = std::env::temp_dir().join(format!("g5proxyusage-dotdot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&global);
        let state = global.join("state");
        fs::create_dir_all(global.join("seats/.hidden-ok")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(global.join("config.yaml"), "port: 1\n").unwrap();
        fs::write(global.join("seats/.hidden-ok/config.yaml"), "port: 1\n").unwrap();
        fs::write(global.join("seats/up.json"), r#"{"seat": "..", "harness": "claude-proxy"}"#).unwrap();
        fs::write(global.join("seats/ok.json"), r#"{"seat": ".hidden-ok", "harness": "claude-proxy"}"#).unwrap();
        let got: Vec<String> = sidecars(&global, &state).into_iter().map(|(_, seat, _)| seat).collect();
        let _ = fs::remove_dir_all(&global);
        assert_eq!(got, vec![".hidden-ok".to_owned()]);
    }

    fn thread_rchar(comm_prefix: &str) -> Option<u64> {
        for entry in fs::read_dir("/proc/self/task").ok()?.flatten() {
            let p = entry.path();
            let comm = fs::read_to_string(p.join("comm")).ok()?;
            if !comm.trim().starts_with(comm_prefix) {
                continue;
            }
            let io = fs::read_to_string(p.join("io")).ok()?;
            for line in io.lines() {
                if let Some(v) = line.strip_prefix("rchar:") {
                    return v.trim().parse().ok();
                }
            }
        }
        None
    }

    #[test]
    fn proxy_usage_ticker_does_not_reread_ledger_via_dead_fold() {
        let root = std::env::temp_dir().join(format!(
            "gen5-proxyusage-ticker-no-dead-fold-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let seat_dir = root.join("seats/alpha");
        let auth_dir = seat_dir.join("auth");
        fs::create_dir_all(&auth_dir).unwrap();
        let pool_file = auth_dir.join("acct.json");
        fs::write(&pool_file, r#"{"type":"codex","email":"a@example.invalid"}"#).unwrap();
        let abs = fs::canonicalize(&pool_file).unwrap();
        let auth_idx = sha256_hex(format!("codex:{}", abs.display()).as_bytes())[..16].to_owned();

        // Seed ~4 MiB of recent request rows (all inside the 7200s window).
        let now = now_epoch_f64();
        let ledger = root.join(LEDGER);
        {
            let mut fh = BufWriter::new(fs::File::create(&ledger).unwrap());
            let pad = "p".repeat(120);
            for i in 0..20_000usize {
                let ts = now - 120.0 + (i as f64) * 0.001;
                let row = json!({
                    "v": 1, "kind": "request", "ts": ts, "at": ts, "seat": "alpha",
                    "source": "a@example.invalid", "model": "m", "pad": pad
                });
                writeln!(fh, "{row}").unwrap();
            }
            fh.flush().unwrap();
        }
        let initial_len = fs::metadata(&ledger).unwrap().len();
        assert!(initial_len > 3_500_000, "seeded ledger must be multi-MB: {initial_len}");

        // Mock sidecar returning 1 record on tick 1 and 1 record on tick 2.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv2 = Arc::clone(&stop_srv);
        let iso = UtcTimestamp::now().unwrap().format_utc_seconds();
        let pages = Arc::new(Mutex::new(vec![
            vec![json!({
                "request_id": "req-tick-1", "timestamp": iso, "source": "a@example.invalid",
                "auth_index": auth_idx, "model": "m", "provider": "codex", "failed": false
            })],
            vec![json!({
                "request_id": "req-tick-2", "timestamp": iso, "source": "a@example.invalid",
                "auth_index": auth_idx, "model": "m", "provider": "codex", "failed": false
            })],
        ]));
        let pages2 = Arc::clone(&pages);
        let srv = thread::spawn(move || {
            while !stop_srv2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = s.read(&mut buf);
                        let mut q = pages2.lock().unwrap();
                        let page = if q.is_empty() { Vec::new() } else { q.remove(0) };
                        let body = serde_json::to_string(&page).unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });

        fs::write(seat_dir.join("config.yaml"), format!("port: {port}\nauth-dir: {}\n", auth_dir.display())).unwrap();
        fs::write(seat_dir.join("mgmt.token"), "sec\n").unwrap();
        fs::write(
            root.join("seats/alpha.json"),
            serde_json::to_vec(&json!({
                "seat": "alpha", "family": "codex", "harness": "claude-proxy",
                "directory": seat_dir.to_str().unwrap()
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(root.join(crate::settings::SETTINGS_FILE), r#"{"proxyusage.meter_every_s": 1}"#).unwrap();

        let meter = Arc::new(ProxyUsageMeter::new(root.clone(), root.clone()));
        let ticker = ProxyUsageTicker::start(meter, root.clone());

        // Wait until tick 2 has drained: proves tick 1 completed its entire loop body (including any post-drain fold).
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut saw_tick2 = false;
        while Instant::now() < deadline {
            if let Ok(mut f) = fs::File::open(&ledger) {
                let _ = f.seek(SeekFrom::Start(initial_len));
                let mut tail = String::new();
                let _ = f.read_to_string(&mut tail);
                if tail.contains("req-tick-2") {
                    saw_tick2 = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        let rchar = thread_rchar("fleetd-proxy-us");
        ticker.stop();
        stop_srv.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&root);

        assert!(saw_tick2, "ticker did not drain req-tick-1 and req-tick-2 in time");
        let rchar = rchar.expect("could not read /proc/self/task/<tid>/io for fleetd-proxy-usage thread");
        assert!(
            rchar < 512_000,
            "ProxyUsageTicker must not re-read proxy-usage.jsonl ({initial_len} bytes) via dead fold_minutes (thread rchar={rchar})"
        );
    }

    /// A record a refused lock or ledger write could not append is parked in proxy-usage.pending.jsonl and drained by
    /// the next pass under the ledger lock: the writer never drops rows it popped (12-15 trim move).
    #[test]
    fn a_refused_ledger_lock_parks_rows_in_pending_and_the_next_pass_drains_them() {
        let root = std::env::temp_dir().join(format!("g5proxyusage-park-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = fs::remove_dir_all(&root);
        let seat_dir = root.join("seats/alpha");
        let auth_dir = seat_dir.join("auth");
        fs::create_dir_all(&auth_dir).unwrap();
        fs::write(auth_dir.join("acct.json"), r#"{"type":"codex","email":"a@example.invalid"}"#).unwrap();
        let abs = fs::canonicalize(auth_dir.join("acct.json")).unwrap();
        let auth_idx = sha256_hex(format!("codex:{}", abs.display()).as_bytes())[..16].to_owned();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let iso = UtcTimestamp::now().unwrap().format_utc_seconds();
        let pages = Arc::new(Mutex::new(vec![
            vec![json!({"request_id": "req-park-1", "timestamp": iso, "source": "a@example.invalid", "auth_index": auth_idx, "model": "m", "provider": "codex", "failed": false})],
            vec![json!({"request_id": "req-park-2", "timestamp": iso, "source": "a@example.invalid", "auth_index": auth_idx, "model": "m", "provider": "codex", "failed": false})],
        ]));
        let stop = Arc::new(AtomicBool::new(false));
        let (p2, s2) = (Arc::clone(&pages), Arc::clone(&stop));
        let srv = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !s2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = s.read(&mut buf);
                        let mut q = p2.lock().unwrap();
                        let page = if q.is_empty() { Vec::new() } else { q.remove(0) };
                        let body = serde_json::to_string(&page).unwrap();
                        let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        fs::write(seat_dir.join("config.yaml"), format!("port: {port}\nauth-dir: {}\n", auth_dir.display())).unwrap();
        fs::write(seat_dir.join("mgmt.token"), "sec\n").unwrap();
        fs::write(root.join("seats/alpha.json"), serde_json::to_vec(&json!({"seat": "alpha", "family": "codex", "harness": "claude-proxy", "directory": seat_dir.to_str().unwrap()})).unwrap()).unwrap();
        let ledger = root.join(LEDGER);
        // Hold the ledger lock past the writer's 5 s wait (from another thread: flock is per open file description).
        let held = Arc::new(AtomicBool::new(true));
        let lock_path = root.join(format!("{LEDGER}.lock"));
        let (h2, stop2) = (Arc::clone(&held), Arc::clone(&stop));
        let holder = thread::spawn(move || {
            let g = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(5), Duration::from_millis(5)).unwrap();
            while h2.load(Ordering::Relaxed) && !stop2.load(Ordering::Relaxed) { thread::sleep(Duration::from_millis(10)); }
            drop(g);
        });
        let meter = ProxyUsageMeter::new(root.clone(), root.clone());
        let _ = meter.run_pass(now_epoch_f64());
        let pending = root.join(PENDING);
        let parked = read_pending(&pending);
        assert_eq!(parked.len(), 2, "the popped request row and its read marker are parked, not dropped: {parked:?}");
        assert!(!fs::read_to_string(&ledger).unwrap_or_default().contains("req-park-1"), "ledger untouched while its lock was held");
        held.store(false, Ordering::Relaxed);
        let _ = holder.join();
        let _ = meter.run_pass(now_epoch_f64());
        let body = fs::read_to_string(&ledger).unwrap();
        assert!(body.contains("req-park-1"), "next pass drained the parked row into the ledger: {body}");
        assert!(read_pending(&pending).is_empty(), "pending drained empty: {:?}", read_pending(&pending));
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn audit7_decode_chunked_rejects_overflow_without_panic() {
        let res = std::panic::catch_unwind(|| {
            decode_chunked(b"ffffffffffffffff\r\nabcd\r\n0\r\n\r\n")
        });
        assert!(
            matches!(res, Ok(Err(_))),
            "overflowing chunk size must return Err without panicking: {res:?}"
        );
    }

    #[test]
    fn audit7_http_pop_rejects_crlf_and_secret_file_traversal() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let r1 = http_pop(
            port,
            "/v0/management\r\nX-Injected: evil",
            10,
            "ok-secret",
            Duration::from_millis(200),
        );
        assert!(r1.is_err(), "CRLF in path must be refused");
        assert!(
            listener.accept().is_err(),
            "CRLF path must be rejected before opening a TCP connection"
        );

        let r2 = http_pop(
            port,
            "/v0/management",
            10,
            "ok-secret\r\nX-Injected: evil",
            Duration::from_millis(200),
        );
        assert!(r2.is_err(), "CRLF in secret must be refused");
        assert!(
            listener.accept().is_err(),
            "CRLF secret must be rejected before opening a TCP connection"
        );

        // Secret file traversal via proxyusage.secret_file = "../escaped.token"
        let root = std::env::temp_dir().join(format!(
            "audit7-proxyusage-secret-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let seat_dir = root.join("seats/alpha");
        let auth_dir = seat_dir.join("auth");
        fs::create_dir_all(&auth_dir).unwrap();
        fs::write(root.join("seats/escaped.token"), "TOP_SECRET_LEAK\n").unwrap();
        fs::write(
            seat_dir.join("config.yaml"),
            format!("port: {port}\nauth-dir: {}\n", auth_dir.display()),
        )
        .unwrap();
        fs::write(
            root.join("seats/alpha.json"),
            serde_json::to_vec(&json!({
                "seat": "alpha", "family": "codex", "harness": "claude-proxy",
                "directory": seat_dir.to_str().unwrap()
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            root.join(crate::settings::SETTINGS_FILE),
            r#"{"proxyusage.secret_file": "../escaped.token"}"#,
        )
        .unwrap();

        let meter = ProxyUsageMeter::new(root.clone(), root.clone());
        let _ = meter.run_pass(now_epoch_f64());
        assert!(
            listener.accept().is_err(),
            "secret_file with path traversal must never read outside sidecar dir or connect"
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn thread_io() -> (u64, u64) {
        let text = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        let mut rchar = 0u64;
        let mut syscr = 0u64;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("rchar:") {
                rchar = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("syscr:") {
                syscr = v.trim().parse().unwrap_or(0);
            }
        }
        (rchar, syscr)
    }

    /// Hub Phase 5 regression + A/B `/proc/thread-self/io` proof for `fleetd-proxy-usage`:
    /// Repeated passes over 60 seat JSONs, a sidecar `config.yaml`, and 20 auth pool `.json` files
    /// must hit `MeterCache` (dropping `rchar` and `syscr` >5x) and invalidate when an auth file changes.
    #[test]
    fn p5_proxy_usage_caches_seats_configs_and_auth_files() {
        let root = std::env::temp_dir().join(format!(
            "p5-proxyusage-cache-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let seats_dir = root.join("seats");
        let sidecar_dir = seats_dir.join("sidecar-0");
        let auth_dir = sidecar_dir.join("auth");
        fs::create_dir_all(&auth_dir).unwrap();

        let pad = "x".repeat(4096);
        for i in 0..60usize {
            let doc = if i == 0 {
                json!({"seat": "sidecar-0", "family": "codex", "harness": "claude-proxy",
                       "directory": sidecar_dir.to_str().unwrap(), "pad": pad})
            } else {
                json!({"seat": format!("seat-{i:02}"), "family": "claude", "harness": "claude-native", "pad": pad})
            };
            fs::write(seats_dir.join(format!("seat-{i:02}.json")), serde_json::to_vec(&doc).unwrap()).unwrap();
        }
        for i in 0..20usize {
            fs::write(
                auth_dir.join(format!("acct-{i:02}.json")),
                serde_json::to_vec(&json!({"type": "codex", "email": format!("u{i}@example.invalid"), "pad": pad})).unwrap(),
            )
            .unwrap();
        }
        fs::write(
            sidecar_dir.join("config.yaml"),
            format!("port: 1\nauth-dir: {}\n# {}\n", auth_dir.display(), pad),
        )
        .unwrap();
        fs::write(root.join(crate::settings::SETTINGS_FILE), r#"{"proxyusage.meter_every_s": 60}"#).unwrap();

        // Cold pass: populates MeterCache across 60 seat files + config.yaml + 20 auth files (~350+ KiB).
        let (c0, cs0) = thread_io();
        let sc = sidecars(&root, &root);
        assert_eq!(sc.len(), 1);
        let cfg = read_config_snap(&sc[0].2.join("config.yaml"));
        let (accts, faults) = pool_accounts(&cfg);
        assert_eq!(accts.len(), 20);
        assert!(faults.is_empty(), "{faults:?}");
        let (c1, cs1) = thread_io();
        let cold_rchar = c1.saturating_sub(c0);
        let cold_syscr = cs1.saturating_sub(cs0);
        assert!(cold_rchar > 300_000, "cold pass must read seeded seat/auth/config files: {cold_rchar}");

        // Warm pass: must hit MeterCache for all 60 seats + config.yaml + 20 auth files.
        let (w0, ws0) = thread_io();
        let sc2 = sidecars(&root, &root);
        assert_eq!(sc2.len(), 1);
        let cfg2 = read_config_snap(&sc2[0].2.join("config.yaml"));
        let (accts2, faults2) = pool_accounts(&cfg2);
        assert_eq!(accts2.len(), 20);
        assert!(faults2.is_empty());
        let (w1, ws1) = thread_io();
        let warm_rchar = w1.saturating_sub(w0);
        let warm_syscr = ws1.saturating_sub(ws0);
        eprintln!("AB_PROXY_USAGE: cold=({cold_rchar} B, {cold_syscr} syscr) warm=({warm_rchar} B, {warm_syscr} syscr)");

        assert!(
            warm_rchar * 10 < cold_rchar && warm_syscr * 4 < cold_syscr,
            "MeterCache must drop rchar >10x and syscr >4x: cold=({cold_rchar} B, {cold_syscr} syscr) warm=({warm_rchar} B, {warm_syscr} syscr)"
        );

        // Invalidation tooth: edit acct-00.json with a new email (different size) -> pool_accounts reflects it.
        fs::write(
            auth_dir.join("acct-00.json"),
            serde_json::to_vec(&json!({"type": "codex", "email": "updated-user@example.invalid", "pad": format!("{pad}y")})).unwrap(),
        )
        .unwrap();
        let (accts3, _) = pool_accounts(&read_config_snap(&sc2[0].2.join("config.yaml")));
        assert!(accts3.values().any(|e| e == "updated-user@example.invalid"));

        // Census must report the bounded caches.
        let c = proxy_usage_cache_census();
        assert!(c.seats >= 60 && c.seats_bound == SEAT_CACHE_MAX);
        assert!(c.configs >= 1 && c.configs_bound == CONFIG_CACHE_MAX);
        assert!(c.auth_files >= 20 && c.auth_bound == AUTH_CACHE_MAX);

        let _ = fs::remove_dir_all(&root);
    }
}
