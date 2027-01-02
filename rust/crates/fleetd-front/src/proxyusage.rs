
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::crypto::sha256_hex;
use fleetd_planner::proxymgmt::{self, parse_top_scalar};
use fleetd_infra::fs::plain_file_name as valid_secret_filename;
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::ledger_resume::{daily_path_for_day, latest_daily_day, utc_day};
use fleetd_infra::time::{now_epoch as now_epoch_f64, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const V: i64 = 1;
const LEDGER: &str = "proxy-usage.jsonl";
/// Rows the meter popped from a sidecar but could not append yet (lock refused or ledger write failed): kept here and
/// drained by the next pass under the ledger lock, never dropped.
const PENDING: &str = "proxy-usage.pending.jsonl";
const GATE_HEADER: &str = "X-Fleet-Keygate";
const FILE_READ_MAX: u64 = 4 * 1024 * 1024;
const SEAT_CACHE_MAX: usize = 512;
pub(crate) const SEEN_CACHE_MAX: usize = SEAT_CACHE_MAX;
const CONFIG_CACHE_MAX: usize = 128;
const AUTH_CACHE_MAX: usize = 512;

#[derive(Clone)]
struct SeatSnap {
    directory: Option<String>,
    proxy_dir: Option<String>,
    harness: Option<String>,
    family: Option<String>,
    /// The run folder of a pi seat, whose own ledger `crate::piusage` reads.
    pi_dir: Option<PathBuf>,
}

/// Is this seat ARCHIVED right now — a standing record in the seat-archive book, not ended?
fn seat_archived(global: &Path, seat: &str) -> Result<bool, String> {
    let (rec, err) = match fleetd_seats::record::archive_live(global, seat) {
        Ok(pair) => pair,
        Err(e) => return Err(e.to_string()),
    };
    match err {
        Some(why) => Err(why.to_string()),
        None => Ok(rec.is_some()),
    }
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
}

/// Fixed loopback usage-queue pop cadence in seconds (formerly `proxyusage.meter_every_s`).
const METER_EVERY_S: u64 = 60;

impl Default for MeterSettings {
    fn default() -> Self {
        Self { management_path: "/v8/management/observability/usage/queue".into(), pop_count: 500, max_pages: 200, secret_file: "mgmt.token".into(), timeout_s: 2.0 }
    }
}

fn load_settings(global: &Path) -> MeterSettings {
    let path = global.join(crate::settings::SETTINGS_FILE);
    let stamp = FileStamp::of_file(&path);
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
    if let Some(s) = m.get("proxyusage.secret_file").and_then(Value::as_str).filter(|s| !s.is_empty()) { out.secret_file = s.to_owned(); }
    if let Some(st) = stamp {
        if FileStamp::of_file(&path) == Some(st) {
            let mut guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.settings = Some((path, st, out.clone()));
        }
    }
    out
}

fn read_config_snap(config_path: &Path) -> ConfigSnap {
    let stamp = FileStamp::of_file(config_path);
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
        if FileStamp::of_file(config_path) == Some(st) {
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
    let stamp = FileStamp::of_file(p);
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
        if FileStamp::of_file(p) == Some(st) {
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
    if let Some(block) = obj.get("allowance_details") {
        if let Some(counted) = block.get("allowance").and_then(Value::as_f64) {
            let source = block.get("billing_source").and_then(Value::as_str).unwrap_or_default();
            kept.insert("allowance".into(), json!({"counted": counted, "billing_source": source}));
        }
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

/// The usage queue's page of records: one GET through the planner's shared management client.
fn http_pop(port: u16, path: &str, count: usize, secret: &str, timeout: Duration) -> Result<Vec<Value>, String> {
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid management path".into());
    }
    let (code, body) = proxymgmt::call(port, "GET", &format!("{path}?count={count}"), secret, None, timeout)?;
    if code == 404 { return Err("management routes not enabled (HTTP 404)".into()); }
    if code == 401 { return Err("management key refused (HTTP 401)".into()); }
    if code != 200 { return Err(format!("HTTP {code}")); }
    let parsed: Value = fleetd_infra::json::decode(&body).map_err(|_| "management response is not JSON".to_owned())?;
    parsed.as_array().cloned().ok_or_else(|| "management response is not a list".to_owned())
}

fn read_seat_snap_cached(path: &Path, name: &str) -> Option<(String, SeatSnap)> {
    let stamp = FileStamp::of_file(path);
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
                    pi_dir: doc.as_object().and_then(fleetd_seats::recipe::pi_run_dir).map(PathBuf::from),
                },
            )
        });
    if let Some(st) = stamp {
        if FileStamp::of_file(path) == Some(st) {
            let mut guard = meter_cache().lock().unwrap_or_else(|e| e.into_inner());
            if guard.seats.len() >= SEAT_CACHE_MAX && !guard.seats.contains_key(path) {
                guard.seats.clear();
            }
            guard.seats.insert(path.to_path_buf(), (st, parsed.clone()));
        }
    }
    parsed
}

fn seat_snaps(state_root: &Path) -> BTreeMap<String, SeatSnap> {
    let mut seats: BTreeMap<String, SeatSnap> = BTreeMap::new();
    for entry in fs::read_dir(state_root.join("seats")).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !name.ends_with(".json") { continue; }
        let Some((seat, snap)) = read_seat_snap_cached(&entry.path(), &name) else { continue };
        seats.insert(seat, snap);
    }
    seats
}

/// Each pi seat's (family, seat, run folder); a folder two records name is one seat's.
fn pi_seats(state_root: &Path) -> Vec<(String, String, PathBuf)> {
    let mut seen = std::collections::HashSet::new();
    seat_snaps(state_root).into_iter()
        .filter_map(|(seat, rec)| Some((rec.family.unwrap_or_else(|| seat.clone()), seat, rec.pi_dir?)))
        .filter(|(_, seat, dir)| fleetd_infra::seat_name::valid_name(seat) && seen.insert(dir.clone()))
        .collect()
}

fn sidecars(global: &Path, state_root: &Path) -> Vec<(String, String, PathBuf)> {
    let seats = seat_snaps(state_root);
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

pub struct ProxyUsageMeter {
    global: PathBuf,
    state_root: PathBuf,
    /// The last answer each seat gave, so an UNREADABLE row is written only when that answer CHANGES
    /// (a resident alarm: `residentpasses.rs` answers `Outcome::Changed` only on `activity != self.seen`).
    /// Keyed by seat name; the value is the seat's status plus the reason behind it.
    seen: Mutex<HashMap<String, (String, Option<String>)>>,
    /// How many seats the last pass skipped (archived, or no proxy running and no change). Reported on the pass line.
    skipped: Mutex<usize>,
    #[cfg(test)]
    pop_count_override: Option<usize>,
}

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

fn read_pending(path: &Path) -> Vec<Vec<u8>> {
    let Ok((raw, _)) = read_no_follow(path, u64::MAX, false) else { return Vec::new() };
    raw.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| l.to_vec()).collect()
}

/// Extract a JSON line's UTC day from its `ts` field, falling back to `fallback_day`.
fn line_utc_day(raw: &[u8], fallback_day: i64) -> i64 {
    fleetd_infra::json::decode::<Value>(raw)
        .ok()
        .and_then(|v| v.get("ts").and_then(Value::as_f64))
        .filter(|t| t.is_finite())
        .map_or(fallback_day, utc_day)
}

/// Touch `<global>/.state/proxy-usage.stamp` so inotify watchers (e.g. `timer:pass:proxy-dead-wall`)
/// wake on daily-rotated appends without watching every file in `<global>`.
fn touch_daily_stamp(global: &Path, ts: f64) {
    let stamp = global.join(".state/proxy-usage.stamp");
    if let Some(parent) = stamp.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let body = format!("{ts:.6}\n");
    let _ = replace_atomic(&stamp, body.as_bytes(), ReplaceOptions { mode: 0o644 });
}

impl ProxyUsageMeter {
    pub fn new(global: PathBuf, state_root: PathBuf) -> Self {
        Self {
            global,
            state_root,
            seen: Mutex::new(HashMap::new()),
            skipped: Mutex::new(0),
            #[cfg(test)]
            pop_count_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn skipped_last_pass(&self) -> usize {
        *self.skipped.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn run_pass(&self, now: f64) -> usize {
        let t0 = Instant::now();
        let s = load_settings(&self.global);
        let (base_ledger, lock_path) = (self.global.join(LEDGER), self.global.join(format!("{LEDGER}.lock")));
        let timeout = fleetd_infra::time::safe_duration_secs(s.timeout_s);
        let mut total_persisted = 0usize;
        let mut wrote_any = false;
        let mut skipped = 0usize;
        let mut active_seats: std::collections::HashSet<String> = std::collections::HashSet::new();
        let feeds = sidecars(&self.global, &self.state_root).into_iter().map(|feed| (feed, false))
            .chain(pi_seats(&self.state_root).into_iter().map(|feed| (feed, true)));
        for ((family, seat, dir), own_ledger) in feeds {
            // An archived seat has no proxy to pop: skipping it is the whole answer.
            // A record that will not read is UNKNOWN, never "not archived": the seat is read as it always was,
            // and its own answer says what is wrong (the meter's existing UNREADABLE arm).
            // A pi seat's ledger is a file, not a proxy: what it spent before it was archived still counts.
            if !own_ledger && matches!(seat_archived(&self.global, &seat), Ok(true)) {
                skipped += 1;
                continue;
            }
            active_seats.insert(seat.clone());
            let cfg_path = dir.join("config.yaml");
            let cfg = read_config_snap(&cfg_path);
            let (accounts, faults) = pool_accounts(&cfg);
            let port = cfg.port.ok().filter(|_| !own_ledger).and_then(|v| v.parse::<u16>().ok());
            let mut look = None;
            let (mut status, mut reason, records): (&str, Option<String>, Vec<Value>) = match port {
                None if own_ledger => match crate::piusage::look(&self.global, &family, &seat, &dir, now) {
                    Ok(got) => { look = Some(got); ("READ", None, Vec::new()) }
                    Err(why) => ("UNREADABLE", Some(why), Vec::new()),
                },
                None => ("UNREADABLE", Some("config names no port".into()), Vec::new()),
                Some(_) if !valid_secret_filename(&s.secret_file) => {
                    ("UNREADABLE", Some("management secret filename invalid".into()), Vec::new())
                }
                Some(p) => match read_no_follow(&dir.join(&s.secret_file), FILE_READ_MAX, false) {
                    Err(e) => ("UNREADABLE", Some(format!("management secret unreadable ({e})")), Vec::new()),
                    Ok((bytes, _)) => {
                        let secret = String::from_utf8_lossy(&bytes).trim().to_owned();
                        #[cfg(test)]
                        let pop_count = self.pop_count_override.unwrap_or(s.pop_count);
                        #[cfg(not(test))]
                        let pop_count = s.pop_count;
                        let (mut drained, mut err_msg) = (Vec::new(), None);
                        for _ in 0..s.max_pages {
                            match http_pop(p, &s.management_path, pop_count, &secret, timeout) {
                                Ok(page) => { let short = page.len() < pop_count; drained.extend(page); if short { break; } }
                                Err(why) => { err_msg = Some(why); break; }
                            }
                        }
                        match err_msg { Some(why) => ("UNREADABLE", Some(why), drained), None => ("READ", None, drained) }
                    }
                },
            };
            let seat_ts = now + t0.elapsed().as_secs_f64();
            let seat_day = utc_day(seat_ts);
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
            if let Some(got) = &mut look {
                events.append(&mut got.events);
                // Nothing said since the last pass: no row and no marker, only the place it was read to.
                if events.is_empty() { got.save(); continue; }
            }
            let unattr = events.iter().filter(|e| e.get("attribution_complete") != Some(&Value::Bool(true))).count();
            let pool = json!({"admitted": accounts.len(), "faults": faults, "unresolved": unresolved});
            let answer = (status.to_owned(), reason.clone());
            let changed = {
                let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
                match seen.get(&seat) {
                    Some(last) if *last == answer => false,
                    _ => {
                        if !seen.contains_key(&seat) {
                            while seen.len() >= SEEN_CACHE_MAX {
                                let Some(evict) = seen
                                    .keys()
                                    .find(|k| !active_seats.contains(*k))
                                    .cloned()
                                    .or_else(|| seen.keys().next().cloned())
                                else {
                                    break;
                                };
                                seen.remove(&evict);
                            }
                        }
                        seen.insert(seat.clone(), answer);
                        true
                    }
                }
            };
            // A later page can fail the same way on successive passes. Only the read marker
            // repeats: the earlier pages have already been popped and must be persisted or parked.
            let repeated_error = status == "UNREADABLE" && !changed;
            if repeated_error && events.is_empty() {
                skipped += 1;
                continue;
            }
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
                    // Never write backwards into an older day once a newer UTC day file already exists on disk,
                    // so readers whose cursor already advanced onto the newer day never miss a late-drained row.
                    let mut newest_day = latest_daily_day(&base_ledger);
                    let mut open_day: Option<(i64, fs::File)> = None;
                    let mut persisted = 0usize;
                    let mut open_err: Option<String> = None;
                    for (idx, line) in lines.iter().enumerate() {
                        let raw_day = if idx < spooled_n { line_utc_day(line, seat_day) } else { seat_day };
                        let target_day = newest_day.map_or(raw_day, |n| n.max(raw_day));
                        newest_day = Some(target_day);
                        let need_open = open_day.as_ref().is_none_or(|(d, _)| *d != target_day);
                        if need_open {
                            if let Some((_, mut prev)) = open_day.take() {
                                let _ = prev.flush();
                            }
                            let day_path = daily_path_for_day(&base_ledger, target_day);
                            match open_no_follow(&day_path, OpenOptions::new().create(true).append(true), false) {
                                Ok(fh) => open_day = Some((target_day, fh)),
                                Err(e) => {
                                    open_err = Some(format!("ledger open failed ({e})"));
                                    break;
                                }
                            }
                        }
                        if let Some((_, ref mut fh)) = open_day {
                            let mut b = line.clone();
                            b.push(b'\n');
                            if fh.write_all(&b).is_ok() {
                                persisted += 1;
                                wrote_any = true;
                            } else {
                                open_err = Some(format!("ledger refused {} of {} row(s)", lines.len() - persisted, lines.len()));
                                break;
                            }
                        }
                    }
                    let refused = lines.len() - persisted;
                    let mut parked = 0usize;
                    if refused > 0 {
                        if replace_pending(&pending_path, &pending_lock, &lines[persisted..]) { parked = refused; }
                    } else if spooled_n > 0 {
                        let _ = replace_pending(&pending_path, &pending_lock, &[]);
                    }
                    let mine = persisted.saturating_sub(spooled_n).min(events.len());
                    if let Some(got) = look.as_ref().filter(|_| refused == 0 || parked > 0) { got.save(); }
                    if mine < events.len() || (spooled_n > 0 && open_err.is_some()) {
                        if mine < events.len() { status = "FAILED-PERSIST"; }
                        if let Some(e) = &open_err {
                            reason = Some(format!("{e} of its seat's read; parked {} in {} for the next pass{}", parked, PENDING,
                                if parked == 0 && refused > 0 { "; NOT parked: rows lost" } else { "" }));
                        }
                    }
                    let marker_day = newest_day.map_or(seat_day, |n| n.max(seat_day));
                    // Never silence a persistence failure just because the pop error repeated.
                    let marker_bytes = (!repeated_error || open_err.is_some())
                        .then(|| fleetd_infra::json::encode(&marker(status, &reason, mine, parked)));
                    if let Some(Ok(mut b)) = marker_bytes {
                        b.push(b'\n');
                        let wrote_marker = match open_day.as_mut() {
                            Some((d, fh)) if *d == marker_day => fh.write_all(&b).is_ok(),
                            _ => {
                                if let Some((_, mut prev)) = open_day.take() {
                                    let _ = prev.flush();
                                }
                                let mp = daily_path_for_day(&base_ledger, marker_day);
                                open_no_follow(&mp, OpenOptions::new().create(true).append(true), false)
                                    .ok()
                                    .is_some_and(|mut fh| {
                                        let ok = fh.write_all(&b).is_ok();
                                        let _ = fh.flush();
                                        ok
                                    })
                            }
                        };
                        if wrote_marker {
                            wrote_any = true;
                        }
                    }
                    if let Some((_, mut fh)) = open_day.take() {
                        let _ = fh.flush();
                    }
                    total_persisted += mine;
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
                    if let Some(got) = look.as_ref().filter(|_| ok) { got.save(); }
                    if !ok && !events.is_empty() {
                        eprintln!("proxy-usage: ledger lock refused ({e}) and parking failed: {} record(s) lost", events.len());
                    }
                }
            }
        }
        // Prune departed and archived seats from `seen` each pass so the map never accumulates dead seat history.
        {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            seen.retain(|seat, _| active_seats.contains(seat));
        }
        if wrote_any {
            touch_daily_stamp(&self.global, now + t0.elapsed().as_secs_f64());
        }
        *self.skipped.lock().unwrap_or_else(|e| e.into_inner()) = skipped;
        if skipped > 0 {
            eprintln!("proxy-usage: pass persisted {total_persisted} row(s), skipped {skipped} seat(s) (archived, or no proxy running and no change)");
        }
        total_persisted
    }
}

pub(crate) struct ProxyUsageTicker { stop: Arc<(Mutex<bool>, Condvar)>, thread: Mutex<Option<thread::JoinHandle<()>>> }

impl ProxyUsageTicker {
    pub(crate) fn start(meter: Arc<ProxyUsageMeter>, global: PathBuf) -> Self {
        Self::start_every(meter, global, METER_EVERY_S)
    }

    fn start_every(meter: Arc<ProxyUsageMeter>, global: PathBuf, every_s: u64) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new().name("fleetd-proxy-usage".into()).spawn(move || {
            let witness_every = Duration::from_secs(crate::notary::witness::NOTARY_WITNESS_EVERY_S);
            let mut notary_witness = crate::notary::witness::SeatWitnessLoop::default();
            let now = Instant::now();
            let period = Duration::from_secs(every_s.max(1));
            let mut next_meter = now + period;
            let mut next_witness = now + witness_every;
            loop {
                let next_due = next_meter.min(next_witness);
                let delay = next_due.saturating_duration_since(Instant::now());
                let (lock, cv) = &*stop_bg;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard { break; }
                let (guard, _) = cv.wait_timeout(guard, delay).unwrap_or_else(|e| e.into_inner());
                if *guard { break; }
                drop(guard);
                let wake = Instant::now();
                if wake >= next_meter {
                    let _ = fleetd_infra::dutyio::fold("fleetd-proxy-usage", || meter.run_pass(now_epoch_f64()));
                    next_meter = Instant::now() + period;
                }
                if wake >= next_witness {
                    let report = fleetd_infra::dutyio::fold("fleetd-proxy-usage", || notary_witness.run_pass(&global));
                    for (seat, why) in &report.errors {
                        eprintln!("notary-witness: {seat}: {why}");
                    }
                    next_witness = Instant::now() + witness_every;
                }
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
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::io::{BufWriter, Read};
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
        fs::create_dir_all(state.join("seats")).unwrap();
        fs::write(global.join("config.yaml"), "port: 1\n").unwrap();
        fs::write(global.join("seats/.hidden-ok/config.yaml"), "port: 1\n").unwrap();
        fs::write(state.join("seats/up.json"), r#"{"seat": "..", "harness": "claude-proxy"}"#).unwrap();
        fs::write(state.join("seats/ok.json"), r#"{"seat": ".hidden-ok", "harness": "claude-proxy"}"#).unwrap();
        let got: Vec<String> = sidecars(&global, &state).into_iter().map(|(_, seat, _)| seat).collect();
        let _ = fs::remove_dir_all(&global);
        assert_eq!(got, vec![".hidden-ok".to_owned()]);
    }

    #[test]
    fn a_ledger_row_carries_the_proxys_allowance_details_as_its_allowance() {
        let accounts = HashMap::new();
        let rec = json!({"timestamp": "2026-11-19T13:10:40Z", "model": "glm-5.3", "provider": "opencode-go",
                         "allowance_details": {"allowance": 0.0123, "list_cost": 0.03, "billing_source": "go"}});
        let row = request_event("subq", "s", Some(1), Some(2), &rec, 1_763_500_000.0, &accounts).expect("a row");
        assert_eq!(row["allowance"], json!({"counted": 0.0123, "billing_source": "go"}));
        assert!(row.get("allowance_details").is_none(), "the raw queue field is not copied; the reader's block is");
        let plain = request_event("subq", "s", Some(1), Some(2), &json!({"timestamp": "2026-11-19T13:10:45Z", "model": "glm-5.3"}), 1_763_500_000.0, &accounts).unwrap();
        assert!(plain.get("allowance").is_none(), "no field is no allowance, never a zero");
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
            "fleet-proxyusage-ticker-no-dead-fold-{}",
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
                        if stop_srv2.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = loop {
                            match s.read(&mut buf) {
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                other => break other,
                            }
                        };
                        let mut q = pages2.lock().unwrap();
                        let page = if q.is_empty() { Vec::new() } else { q.remove(0) };
                        let body = serde_json::to_string(&page).unwrap();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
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
        let meter = Arc::new(ProxyUsageMeter::new(root.clone(), root.clone()));
        let ticker = ProxyUsageTicker::start_every(meter, root.clone(), 1);

        // Wait until tick 2 has drained into today's UTC day file: proves tick 1 completed its entire loop body.
        let today_ledger = daily_path_for_day(&ledger, utc_day(now_epoch_f64()));
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut saw_tick2 = false;
        while Instant::now() < deadline {
            if let Ok(tail) = fs::read_to_string(&today_ledger) {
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
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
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
    /// the next pass under the ledger lock: the writer never drops rows it popped.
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
            while !s2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        if s2.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = loop {
                            match s.read(&mut buf) {
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                other => break other,
                            }
                        };
                        let mut q = p2.lock().unwrap();
                        let page = if q.is_empty() { Vec::new() } else { q.remove(0) };
                        let body = serde_json::to_string(&page).unwrap();
                        let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        fs::write(seat_dir.join("config.yaml"), format!("port: {port}\nauth-dir: {}\n", auth_dir.display())).unwrap();
        fs::write(seat_dir.join("mgmt.token"), "sec\n").unwrap();
        fs::write(root.join("seats/alpha.json"), serde_json::to_vec(&json!({"seat": "alpha", "family": "codex", "harness": "claude-proxy", "directory": seat_dir.to_str().unwrap()})).unwrap()).unwrap();
        let ledger = root.join(LEDGER);
        // Hold the ledger lock past the writer's 5 s wait (from another thread: flock is per open file description).
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let lock_path = root.join(format!("{LEDGER}.lock"));
        let holder = thread::spawn(move || {
            let g = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(5), Duration::from_millis(5)).unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
            drop(g);
        });
        locked_rx.recv_timeout(Duration::from_secs(5)).expect("holder acquired ledger lock");
        let meter = ProxyUsageMeter::new(root.clone(), root.clone());
        let pass_ts = now_epoch_f64();
        let today_ledger = daily_path_for_day(&ledger, utc_day(pass_ts));
        let _ = meter.run_pass(pass_ts);
        let pending = root.join(PENDING);
        let parked = read_pending(&pending);
        assert_eq!(parked.len(), 2, "the popped request row and its read marker are parked, not dropped: {parked:?}");
        assert!(!fs::read_to_string(&today_ledger).unwrap_or_default().contains("req-park-1"), "ledger untouched while its lock was held");
        drop(release_tx);
        let _ = holder.join();
        let _ = meter.run_pass(pass_ts + 1.0);
        let body = fs::read_to_string(&today_ledger).unwrap();
        assert!(body.contains("req-park-1"), "next pass drained the parked row into the ledger: {body}");
        assert!(read_pending(&pending).is_empty(), "pending drained empty: {:?}", read_pending(&pending));
        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = srv.join();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_curated_record_keeps_the_proxys_allowance_details_as_its_allowance() {
        let accounts = HashMap::new();
        let rec = json!({"timestamp": "2026-11-19T13:10:40Z", "model": "glm-5.3", "source": "cred:12345678",
                         "allowance_details": {"allowance": 0.0123, "list_cost": 0.03, "billing_source": "go"}});
        let kept = curate(&rec, &accounts).expect("the record curates");
        assert_eq!(kept.get("allowance"), Some(&json!({"counted": 0.0123, "billing_source": "go"})));
        assert!(kept.get("allowance_details").is_none(), "the raw queue field is not copied; the reader's block is");
        let row = request_event("subq", "s", Some(1), Some(2), &rec, 1_763_500_000.0, &accounts).expect("a row");
        assert_eq!(row["allowance"], json!({"counted": 0.0123, "billing_source": "go"}));

        let plain = curate(&json!({"timestamp": "2026-11-19T13:10:45Z", "model": "glm-5.3"}), &accounts).unwrap();
        assert!(plain.get("allowance").is_none(), "no field is no allowance, never a zero");

        let wordless = curate(&json!({"allowance_details": {"allowance": "0.5"}}), &accounts).unwrap();
        assert!(wordless.get("allowance").is_none(), "a non-number is not an allowance: {wordless:?}");
    }

    #[test]
    fn audit7_decode_chunked_rejects_overflow_without_panic() {
        let res = std::panic::catch_unwind(|| {
            proxymgmt::decode_chunked(b"ffffffffffffffff\r\nabcd\r\n0\r\n\r\n")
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
            "/v8/management\r\nX-Injected: evil",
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
            "/v8/management",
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

    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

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
        fs::write(root.join(crate::settings::SETTINGS_FILE), r#"{}"#).unwrap();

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

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn meter_appends_to_utc_day_files_and_rotates_at_utc_midnight() {
        let root = std::env::temp_dir().join(format!(
            "g5proxyusage-daily-rotate-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let seat_dir = root.join("seats/alpha");
        let auth_dir = seat_dir.join("auth");
        fs::create_dir_all(&auth_dir).unwrap();
        fs::write(auth_dir.join("acct.json"), r#"{"type":"codex","email":"a@example.invalid"}"#).unwrap();
        let abs = fs::canonicalize(auth_dir.join("acct.json")).unwrap();
        let auth_idx = sha256_hex(format!("codex:{}", abs.display()).as_bytes())[..16].to_owned();

        let t1 = UtcTimestamp::parse_rfc3339("2026-12-15T23:55:00Z").unwrap().as_unix_f64();
        let t2 = UtcTimestamp::parse_rfc3339("2026-12-16T00:05:00Z").unwrap().as_unix_f64();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let pages = Arc::new(Mutex::new(vec![
            vec![json!({
                "request_id": "req-day1", "timestamp": "2026-12-15T23:54:50Z",
                "source": "a@example.invalid", "auth_index": auth_idx, "model": "m",
                "provider": "codex", "failed": false
            })],
            vec![json!({
                "request_id": "req-day2", "timestamp": "2026-12-16T00:04:50Z",
                "source": "a@example.invalid", "auth_index": auth_idx, "model": "m",
                "provider": "codex", "failed": false
            })],
        ]));
        let stop = Arc::new(AtomicBool::new(false));
        let (p2, s2) = (Arc::clone(&pages), Arc::clone(&stop));
        let srv = thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        if s2.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = s.read(&mut buf);
                        let mut q = p2.lock().unwrap();
                        let page = if q.is_empty() { Vec::new() } else { q.remove(0) };
                        let body = serde_json::to_string(&page).unwrap();
                        let _ = s.write_all(format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        ).as_bytes());
                    }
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

        let meter = ProxyUsageMeter::new(root.clone(), root.clone());
        assert_eq!(meter.run_pass(t1), 1);
        assert_eq!(meter.run_pass(t2), 1);
        stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = srv.join();

        let day15 = root.join("proxy-usage-2026-12-15.jsonl");
        let day16 = root.join("proxy-usage-2026-12-16.jsonl");
        let legacy = root.join(LEDGER);
        assert!(!legacy.exists(), "writer must not create monolithic proxy-usage.jsonl once rotating daily");
        let body15 = fs::read_to_string(&day15).expect("day 15 UTC file must exist");
        let body16 = fs::read_to_string(&day16).expect("day 16 UTC file must exist");
        assert!(body15.contains("req-day1") && !body15.contains("req-day2"), "day 15 body: {body15}");
        assert!(body16.contains("req-day2") && !body16.contains("req-day1"), "day 16 body: {body16}");
        let _ = fs::remove_dir_all(&root);
    }

    /// Ground truth this tooth stands on: a 40 MiB tail holds ~60,895 `read` rows against ~11,972 `request` rows, and
    /// the same ~84 seat names each pass — 55,937 UNREADABLE against 4,958 READ. Most of those seats are archived (63
    /// records in the live `.state/seat-archive` book) or have no proxy running, yet every 60 s pass wrote a
    /// could-not-read row for each. A resident alarm answers `Outcome::Changed` only when what it saw differs from what
    /// it last saw (`residentpasses.rs` `ProxyAddrPass`: `if activity != self.seen`); this is the same shape on the
    /// meter.
    #[test]
    fn the_meter_skips_archived_and_down_seats_and_says_unreadable_only_on_a_change() {
        let root = std::env::temp_dir().join(format!(
            "g5proxyusage-skip-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::write(root.join(crate::settings::SETTINGS_FILE), r#"{}"#).unwrap();

        // A seat whose sidecar answers: `config.yaml` + `mgmt.token` + a `claude-proxy` record. When `serve`, a mock
        // management sidecar listens on its port and normally answers one empty page, so the seat answers READ; its
        // stop flag lets the test end that. `serve == false` is a seat whose proxy does not run — nothing listens.
        let mut stops: HashMap<String, Arc<AtomicBool>> = HashMap::new();
        let mut failing: HashMap<String, Arc<AtomicBool>> = HashMap::new();
        let mut ports: HashMap<String, u16> = HashMap::new();
        let mut handles: HashMap<String, thread::JoinHandle<()>> = HashMap::new();
        // The seat record is written by the crate's OWN sanctioned writer (`fleetd_seats::record::put_map`),
        // never a raw `fs::write` on a seat path: the sole-writer tripwire
        // (`fleetd-seats/tests/record_teeth.rs::no_second_source_writes_the_seat_record_path`) fails a second
        // source that writes `<...>/seats/<seat>.json` itself. `Register::new(records, seats_root)` with both
        // roots under `root` writes exactly the `<root>/seats/<seat>.json` path `sidecars` reads.
        let register = fleetd_seats::record::Register::new(root.join("seats"), root.join("seats"));
        let mut seat = |name: &str, serve: bool| -> PathBuf {
            let dir = root.join("seats").join(name);
            let auth_dir = dir.join("auth");
            fs::create_dir_all(&auth_dir).unwrap();
            fs::write(auth_dir.join("acct.json"), r#"{"type":"codex","email":"a@example.invalid"}"#).unwrap();
            let port = if serve {
                // The sidecar's wait IS its listener: a blocking `accept` parks the thread until the meter's call
                // arrives, and the kernel completes the handshake, so the call is answered at once. Nothing polls
                // and nothing sleeps (checks/wallclock: TEST_SLEEP). Ending it is a connection to the same
                // listener, which wakes the parked `accept` and turns the stop flag's check.
                let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let bound = listener.local_addr().unwrap().port();
                let stop = Arc::new(AtomicBool::new(false));
                stops.insert(name.to_owned(), Arc::clone(&stop));
                let fail = Arc::new(AtomicBool::new(false));
                failing.insert(name.to_owned(), Arc::clone(&fail));
                ports.insert(name.to_owned(), bound);
                let partial = name == "partial";
                let (srv, s2, f2) = (Arc::new(listener), Arc::clone(&stop), fail);
                let handle = thread::spawn(move || {
                    let mut page = 0;
                    while !s2.load(Ordering::Acquire) {
                        let Ok((mut stream, _)) = srv.accept() else { break };
                        if s2.load(Ordering::Acquire) {
                            break;
                        }
                        // Read the request before answering: closing on an unread request resets the peer.
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let _ = stream.read(&mut buf);
                        // Each partial pass pops one distinct request, then hits the same second-page error.
                        page += 1;
                        let (code, body) = if f2.load(Ordering::Acquire) {
                            ("503 Unavailable", "[]")
                        } else {
                            match (partial, page) {
                                (false, _) => ("200 OK", "[]"),
                                (true, 1) => ("200 OK", r#"[{"request_id":"first"}]"#),
                                (true, 3) => ("200 OK", r#"[{"request_id":"second"}]"#),
                                _ => ("503 Unavailable", "[]"),
                            }
                        };
                        let resp = format!("HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                });
                handles.insert(name.to_owned(), handle);
                bound
            } else {
                // A port nothing listens on: this seat's proxy does not run.
                1
            };
            fs::write(dir.join("config.yaml"), format!("port: {port}\nauth-dir: {}\n", auth_dir.display())).unwrap();
            fs::write(dir.join("mgmt.token"), "sec\n").unwrap();
            // The record goes through the sanctioned writer, never a raw `fs::write` on the seat path (see the
            // `register` comment above): `put_map` writes the same `<root>/seats/<seat>.json` the meter reads.
            let mut rec = json!({
                "seat": name, "family": "codex", "harness": "claude-proxy", "directory": dir.to_str().unwrap()
            })
            .as_object()
            .cloned()
            .unwrap();
            fleetd_seats::record::put_map(&register, name, &mut rec).unwrap();
            dir
        };
        // alpha, bravo, charlie and delta all answer (READ); archived is a real archived seat whose proxy is down.
        seat("alpha", true);
        seat("bravo", true);
        seat("charlie", true);
        seat("delta", true);
        seat("partial", true);
        let missing = seat("missing", true).join("mgmt.token");
        fs::remove_file(&missing).unwrap();

        // The archived seat: a real archive record in the seat-archive book, standing (not ended).
        seat("archived", false);
        let archive = fleetd_seats::record::archive_mark(
            &root, "archived", "the seat is archived for this tooth", "a test", "test", now_epoch_f64(),
        ).unwrap();
        assert!(archive.get("ended").is_none_or(Value::is_null), "the fixture's archive must be standing");

        let mut meter = ProxyUsageMeter::new(root.clone(), root.clone());
        meter.pop_count_override = Some(1);
        let rows = || -> Vec<Value> {
            let mut out = Vec::new();
            let mut entries: Vec<String> = fs::read_dir(&root).map(|d| d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
            entries.sort();
            for name in entries {
                if !name.starts_with("proxy-usage") || !name.ends_with(".jsonl") { continue; }
                let text = fs::read_to_string(root.join(&name)).unwrap_or_default();
                out.extend(text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()));
            }
            out
        };
        let unreadable = |rows: &[Value], seat: &str| -> Vec<Value> {
            rows.iter()
                .filter(|r| r["kind"] == Value::String("read".into()) && r["seat"] == Value::String(seat.into())
                    && r["status"] == Value::String("UNREADABLE".into()))
                .cloned().collect()
        };

        // ---- pass 1: the archived seat is SKIPPED — a seat with no proxy running draws no could-not-read row,
        // even the first time the meter sees it.
        let _ = meter.run_pass(now_epoch_f64());
        let first = rows();
        assert!(unreadable(&first, "archived").is_empty(),
            "an archived seat must not draw a could-not-read row: {:?}", unreadable(&first, "archived"));
        // READ and request rows stay as they are: the seats that answer still draw their read marker.
        for up in ["alpha", "bravo", "charlie", "delta"] {
            assert!(first.iter().any(|r| r["kind"] == Value::String("read".into()) && r["seat"] == Value::String(up.into())
                    && r["status"] == Value::String("READ".into())),
                "a seat that answers must still draw its READ marker: {first:?}");
        }

        // ---- pass 2: bravo's proxy stops answering. Its answer CHANGED (READ -> UNREADABLE HTTP 503), so it draws
        // one row, and only one; charlie keeps answering the same, so it draws nothing new.
        // Stopping it by closing the listener is not done here: closing frees bravo's ephemeral port for any other
        // test's `bind(("127.0.0.1", 0))` in this binary, which then takes the meter's connect and resets or
        // refuses it, so pass 2 and pass 3 see two different reasons (104 then 111) and bravo draws two rows
        // (job_0db7b02f6e94018cb8e4ca11, 2 of 5 whole runs). Keeping the listener bound and answering 503 changes
        // the answer without ever handing the port away.
        failing.get("bravo").unwrap().store(true, Ordering::Release);
        let _ = meter.run_pass(now_epoch_f64());
        let second = rows();
        assert!(unreadable(&second, "archived").is_empty(),
            "an archived seat must stay skipped on every pass: {:?}", unreadable(&second, "archived"));
        let bravo_rows = unreadable(&second, "bravo");
        assert_eq!(bravo_rows.len(), 1,
            "a seat whose answer changed draws exactly one UNREADABLE row, not one per pass: {bravo_rows:?}");
        assert!(unreadable(&second, "charlie").is_empty(),
            "a seat whose answer did not change draws no new row: {:?}", unreadable(&second, "charlie"));

        assert_eq!(unreadable(&second, "missing").len(), 1, "the same missing file is reported once");
        assert_eq!(unreadable(&second, "partial").len(), 1, "the same page error is reported once");
        let requests: Vec<_> = second.iter().filter(|r| r["seat"] == "partial" && r["kind"] == "request")
            .map(|r| r["request_id"].as_str().unwrap()).collect();
        assert_eq!(requests, ["first", "second"], "a repeated page error must not discard an earlier pop");

        // ---- pass 3: the missing file is now a directory. The status holds, but the reason changed.
        fs::create_dir(&missing).unwrap();
        let _ = meter.run_pass(now_epoch_f64());
        let third = rows();
        let changed = unreadable(&third, "missing");
        assert_eq!(changed.len(), 2);
        assert_ne!(changed[0]["reason"], changed[1]["reason"]);
        assert_eq!(unreadable(&third, "partial").len(), 1);
        for seat in ["bravo", "charlie"] {
            let n = unreadable(&third, seat).len();
            assert!(n <= 1, "a seat whose answer did not change draws no new row: {seat} has {n}: {:?}", unreadable(&third, seat));
        }
        // The skipped seats are counted on the pass line (the resident's stderr journal), never written as rows.
        // The count is the archived seat plus the seats whose answer held.
        assert_eq!(meter.skipped_last_pass(), 3,
            "archived, bravo and partial have no new rows: {}", meter.skipped_last_pass());
        for (name, stop) in &stops {
            stop.store(true, Ordering::Release);
            // Wake each parked sidecar so its thread ends and the test leaves nothing listening.
            if let Some(port) = ports.get(name) { let _ = TcpStream::connect(("127.0.0.1", *port)); }
        }
        for (_, handle) in handles {
            let _ = handle.join();
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn proxy_usage_seen_prunes_departed_seats_and_enforces_cap() {
        let root = std::env::temp_dir().join(format!(
            "proxyusage-seen-bound-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("seats")).unwrap();
        let register = fleetd_seats::record::Register::new(root.join("seats"), root.join("seats"));
        let add_seat = |name: &str| {
            let dir = root.join("seats").join(name);
            fs::create_dir_all(&dir).unwrap();
            // Empty config.yaml -> immediate UNREADABLE ("config names no port") with zero network I/O.
            fs::write(dir.join("config.yaml"), "").unwrap();
            let mut rec = json!({
                "seat": name,
                "family": "codex",
                "harness": "claude-proxy",
                "directory": dir.to_str().unwrap(),
            })
            .as_object()
            .cloned()
            .unwrap();
            fleetd_seats::record::put_map(&register, name, &mut rec).unwrap();
        };

        add_seat("live-a");
        add_seat("archived-b");
        add_seat("departed-c");

        let meter = ProxyUsageMeter::new(root.clone(), root.clone());
        let _ = meter.run_pass(now_epoch_f64());
        assert_eq!(meter.seen.lock().unwrap().len(), 3, "pass 1 should record all three live seats");

        // Archive one seat and remove another; the next pass must prune both from `seen`.
        fleetd_seats::record::archive_mark(
            &root,
            "archived-b",
            "archived for seen-bound test",
            "test",
            "test",
            now_epoch_f64(),
        )
        .unwrap();
        fs::remove_file(root.join("seats").join("departed-c.json")).unwrap();
        let _ = meter.run_pass(now_epoch_f64());
        {
            let held = meter.seen.lock().unwrap();
            assert_eq!(
                held.len(),
                1,
                "departed and archived seats must be pruned from seen: {:?}",
                held.keys().collect::<Vec<_>>()
            );
            assert!(held.contains_key("live-a"));
        }

        // Exceed SEAT_CACHE_MAX with distinct live seats; `seen` must remain capped at SEAT_CACHE_MAX.
        for idx in 0..(SEAT_CACHE_MAX + 8) {
            add_seat(&format!("burst-{idx:04}"));
        }
        let _ = meter.run_pass(now_epoch_f64());
        let final_len = meter.seen.lock().unwrap().len();
        let _ = fs::remove_dir_all(&root);
        assert!(
            final_len <= SEAT_CACHE_MAX,
            "proxyusage.seen grew past cap ({SEAT_CACHE_MAX}): got {final_len}"
        );
    }

    #[test]
    fn the_meter_pops_the_v8_usage_queue_address() {
        let root = std::env::temp_dir().join(format!("g5proxyusage-v8path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("seats")).unwrap();
        fs::write(root.join(crate::settings::SETTINGS_FILE), r#"{}"#).unwrap();
        let dir = root.join("seats").join("alpha");
        let auth_dir = dir.join("auth");
        fs::create_dir_all(&auth_dir).unwrap();
        fs::write(auth_dir.join("acct.json"), r#"{"type":"codex","email":"a@example.invalid"}"#).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let (srv, s2, lg) = (Arc::new(listener), Arc::clone(&stop), Arc::clone(&lines));
        let handle = thread::spawn(move || {
            while !s2.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = srv.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 { continue; }
                let line = String::from_utf8_lossy(&buf[..n]).lines().next().unwrap_or_default().to_owned();
                lg.lock().unwrap().push(line);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]");
                let _ = stream.flush();
            }
        });
        fs::write(dir.join("config.yaml"), format!("port: {port}\nauth-dir: {}\n", auth_dir.display())).unwrap();
        fs::write(dir.join("mgmt.token"), "sec\n").unwrap();
        let register = fleetd_seats::record::Register::new(root.join("seats"), root.join("seats"));
        let mut rec = json!({"seat": "alpha", "family": "codex", "harness": "claude-proxy", "directory": dir.to_str().unwrap()})
            .as_object().cloned().unwrap();
        fleetd_seats::record::put_map(&register, "alpha", &mut rec).unwrap();
        let mut meter = ProxyUsageMeter::new(root.clone(), root.clone());
        meter.pop_count_override = Some(1);
        meter.run_pass(now_epoch_f64());
        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = handle.join();
        let got = lines.lock().unwrap();
        assert_eq!(got.len(), 1, "one pop call: {got:?}");
        assert_eq!(got[0], "GET /v8/management/observability/usage/queue?count=1 HTTP/1.1");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod live_register_tests {
    use super::*;

    #[test]
    fn a_proxy_sidecar_is_named_by_the_live_register_and_no_frozen_record() {
        let global = std::env::temp_dir().join(format!("frozen-records-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let (live, old) = (global.join("fleetd-front/seats"), global.join("seats"));
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        let folder = |name: &str| {
            let dir = global.join("seats").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("config.yaml"), "port: 1\n").unwrap();
        };
        for name in ["livealone", "frozenalone"] { folder(name); }
        std::fs::write(live.join("livealone.json"), r#"{"seat":"livealone","harness":"claude-proxy"}"#).unwrap();
        std::fs::write(old.join("frozenalone.json"), r#"{"seat":"frozenalone","harness":"claude-proxy","session":"other"}"#).unwrap();
        let seats: Vec<String> = sidecars(&global, &global.join("fleetd-front")).into_iter().map(|(_, seat, _)| seat).collect();
        assert_eq!(seats, ["livealone"]);
        let _ = std::fs::remove_dir_all(&global);
    }

    /// Its harness ledger is counted, once, at what the vendor charges; one that calls a loopback address is its
    /// proxy's to count; and the vendor's own word for an empty account closes the budget.
    #[test]
    fn a_pi_seat_on_its_own_key_is_counted_against_its_budget() {
        let root = std::env::temp_dir().join(format!("g5piusage-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let now = UtcTimestamp::parse_rfc3339("2026-12-28T08:00:00Z").unwrap().as_unix_f64();
        let seat = |name: &str, url: &str| {
            let run = root.join("seats").join(name).join("pi");
            fs::create_dir_all(&run).unwrap();
            fs::write(run.join("models.json"), json!({"providers": {"pi-local": {"baseUrl": url, "api": "anthropic-messages", "models": [{"id": "claude-opus-5-6", "maxTokens": 32_000}]}}}).to_string()).unwrap();
            fs::write(root.join("seats").join(format!("{name}.json")), json!({"seat": name, "family": "own-key", "harness": "vendor-cli",
                "agent_cmd": format!("env A=b python3 -I /x/pi_local.py seat --pi /x/pi --config-dir /x/claude /x/recipe.json {}", run.display())}).to_string()).unwrap();
            run.join("pi-local-ledger.jsonl")
        };
        let add = |path: &Path, lines: &[Value]| {
            let mut fh = OpenOptions::new().create(true).append(true).open(path).unwrap();
            for line in lines { writeln!(fh, "{line}").unwrap(); }
        };
        let request = json!({"t": now - 60.0, "ev": "request", "proc": "p", "sent": {"model": "claude-opus-5-6"}});
        let one = 0.4 + 0.02 + 0.5 + 0.8 + 2.0;
        let reply = |at: f64| json!({"t": at, "ev": "response", "proc": "p", "usage": {"input": 100_000, "output": 100_000, "cacheRead": 100_000,
            "cacheWrite": 200_000, "cacheWrite1h": 100_000, "reasoning": 40_000}});
        let (own, proxied) = (seat("own", "https://api.anthropic.com"), seat("proxied", "http://127.0.0.1:18193"));
        for path in [&own, &proxied] { add(path, &[request.clone(), reply(now - 50.0), json!({"t": now - 45.0, "ev": "tool", "proc": "p"})]); }

        let mut doc = Map::new();
        doc.insert(fleetd_planner::apicredit::BUDGETS_KEY.into(), json!(["own=130@2026-12-28T07:00:00Z..2026-12-31T08:00:00Z,reserve=3"]));
        let st = fleetd_planner::settings::Settings::from_doc(doc);
        let meter = ProxyUsageMeter::new(root.clone(), root.clone());
        let spent = |at: f64| fleetd_planner::apicredit::Credit::load(&root, &st, at).accounts["own"].as_ref().unwrap().spent;
        assert_eq!(meter.run_pass(now), 1, "the reply of the seat on its own key, and not the proxied seat's");
        assert!((spent(now) - one).abs() < 1e-9, "${} for one reply of {one}", spent(now));
        assert_eq!(meter.run_pass(now + 60.0), 0, "a reply is counted once");
        // A meter that starts anew goes on where the last one stopped, and still knows the model.
        add(&own, &[reply(now + 70.0)]);
        assert_eq!(ProxyUsageMeter::new(root.clone(), root.clone()).run_pass(now + 120.0), 1);
        assert!((spent(now + 120.0) - 2.0 * one).abs() < 1e-9, "{}", spent(now + 120.0));

        // A summary that hit its cap is billed with no usage of its own; one the vendor refused is not billed.
        let summary = |at: f64, ev: &str, error: &str| json!({"t": at, "ev": ev, "proc": "p", "error": error, "usage": (ev == "compaction").then(|| json!({"input": 50_000}))});
        add(&own, &[summary(now + 80.0, "compaction", ""), summary(now + 81.0, "compaction_failed", "Summarization failed: generation hit the token cap and the summary is incomplete"),
                    summary(now + 82.0, "compaction_failed", "Summarization failed: 400 invalid_request_error"),
                    // A process whose first call is a summary is priced at the seat's own model.
                    json!({"t": now + 83.0, "ev": "compaction", "proc": "new", "usage": {"input": 50_000}})]);
        meter.run_pass(now + 120.0);
        let summaries = 0.2 + (0.2 + 0.64) + 0.2;
        assert!((spent(now + 120.0) - 2.0 * one - summaries).abs() < 1e-9, "{}", spent(now + 120.0));
        // A place an earlier build kept reads the failed summaries again from the start, and each still counts once.
        let place = root.join(".state/pi-usage/own.json");
        let mut kept: Value = serde_json::from_str(&fs::read_to_string(&place).unwrap()).unwrap();
        kept.as_object_mut().unwrap().remove("summed");
        fs::write(&place, kept.to_string()).unwrap();
        assert_eq!(meter.run_pass(now + 125.0), 1);
        assert!((spent(now + 125.0) - 2.0 * one - summaries).abs() < 1e-9, "{}", spent(now + 125.0));
        let gate = |at: f64| fleetd_planner::apicredit::Credit::load(&root, &st, at).gate("own", Some("own-key"));
        assert_eq!(gate(now + 120.0), None);
        add(&own, &[json!({"t": now + 130.0, "ev": "response", "proc": "p", "error": "400 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.\"}}"})]);
        meter.run_pass(now + 180.0);
        assert!(gate(now + 180.0).is_some(), "the vendor says the account is empty");
        let _ = fs::remove_dir_all(&root);
    }

}
