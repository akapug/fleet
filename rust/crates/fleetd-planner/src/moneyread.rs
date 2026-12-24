
use crate::capacity::{read_register, read_register_with_front, Seat};
use crate::gz;
use crate::orcaread::{append_lines, write_record};
use crate::settings::Settings;
use crate::vendorread::provider_blocks;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::child::capped;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::{read_no_follow, read_no_follow_meta};
use fleetd_infra::heap::{HeapSize, Reading};
use fleetd_infra::json::py_eq_int;
use fleetd_infra::time::{days_from_civil, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

pub const SNAPSHOT_VERSION: u64 = 1;
pub const DEVIN_READER: &str = "devin-user-status";
pub const KIMI_READER: &str = "kimi-code-usage";
pub const PASS_ID: &str = "timer:pass:moneyread";
pub const PASS_DOC: &str = "the money readers pass: probes devin-user-status and kimi-code-usage into .state/money-readers.json preserving carried readers and appends money-history.jsonl";

const OWNED: [&str; 2] = [DEVIN_READER, KIMI_READER];
const DEVIN_URL: &str = "https://server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const DEVIN_CLIENT: (&str, &str) = ("chisel", "3000.10.21");
const DEVIN_DAY: &str = "1d";
const DEVIN_WEEK: &str = "7d";
const DEVIN_FREE: &str = "free-limit";
const KIMI_CODE_ENDPOINT: &str = "https://api.kimi.com/coding/v1";
const TIMEOUT_S: u64 = 10;
const CHILD_GRACE: Duration = Duration::from_secs(4);
const MAX_BODY: usize = 1 << 20;
const SNAPSHOT_MAX_BYTES: u64 = 16 << 20;
const RECORD_MAX_BYTES: u64 = 1 << 20;
const DAY_S: i64 = 86_400;
const DEVIN_FREE_WINDOW_S: i64 = 3600;
/// A settings file that does not read is retried on this cadence: slower than the worker poll so a corrupt file
/// cannot spin the pass, faster than moneyread.interval_s so a repaired file is noticed within a minute. A failure
/// cadence inside the pass, not an operator dial.
const SETTINGS_RETRY: Duration = Duration::from_secs(60);
/// The shortest a reported devin free-limit window reads: under it the window would claim to have closed while the
/// refusal line that opened it is still fresh.
const FREE_WINDOW_MIN_S: f64 = 60.0;
/// A devin quota field is a percent; past 100 the parse refuses the reading rather than invent one.
const QUOTA_PERCENT_MAX: u64 = 100;
/// RFC3339 fractional seconds are kept to nanosecond precision; further digits are cut, never rounded.
const ISO_FRAC_DIGITS_MAX: usize = 9;
const RATE_LIMIT_KIND: &str = "rate-limit";
const DEVIN_FREE_EVIDENCE_S: f64 = 7.0 * 86_400.0;
const DEVIN_LOG_TAIL: u64 = 1 << 18;
const DEVIN_GZ_MAX: usize = 64 << 20;
/// Bounded stat-keyed cache of closed `.log.gz` free-limit scans (dev, ino, len, mtime),
/// eliminating repeated reads and decompressions of unchanged rotated Devin CLI logs.
const GZ_CACHE_MAX: usize = 256;
const OLD_DOWN: &str = "desired-down.json";
const DEVIN_REFUSAL_LEADS: [&str; 2] = ["Reached free model rate limit", "Reached request rate limit"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

pub type SendFn = Arc<dyn Fn(&HttpRequest) -> Result<Vec<u8>, String> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefreshSummary {
    pub readers: usize,
    pub accounts: usize,
    pub appended: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DevinStatus {
    pub plan: Option<String>,
    pub daily: Option<(f64, f64)>,
    pub weekly: Option<(f64, f64)>,
}


enum PbVal {
    Varint(u64),
    Bytes(Vec<u8>),
}

/// protobuf varint wire format: 7 payload bits a byte, 0x80 marks continuation — the format's own shape, not a knob.
fn pb_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let bits = (value & 0x7f) as u8;
        value >>= 7;
        out.push(bits | if value != 0 { 0x80 } else { 0 });
        if value == 0 {
            return out;
        }
    }
}

fn pb_bytes(field: u32, data: &[u8]) -> Vec<u8> {
    let mut out = pb_varint((u64::from(field) << 3) | 2);
    out.extend(pb_varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}

fn pb_read_varint(buf: &[u8], mut at: usize) -> Result<(u64, usize), String> {
    let (mut value, mut shift) = (0u64, 0u32);
    loop {
        if at >= buf.len() || shift > 63 {
            return Err("truncated varint".into());
        }
        let byte = buf[at];
        at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Ok((value, at));
        }
    }
}

fn pb_fields(buf: &[u8]) -> Result<BTreeMap<u64, Vec<PbVal>>, String> {
    let (mut out, mut at): (BTreeMap<u64, Vec<PbVal>>, usize) = (BTreeMap::new(), 0);
    while at < buf.len() {
        let (key, next) = pb_read_varint(buf, at)?;
        at = next;
        let (field, wire) = (key >> 3, key & 7);
        let val = match wire {
            0 => {
                let (v, next) = pb_read_varint(buf, at)?;
                at = next;
                PbVal::Varint(v)
            }
            1 | 2 | 5 => {
                let size = match wire {
                    1 => 8usize,
                    5 => 4usize,
                    _ => {
                        let (len, next) = pb_read_varint(buf, at)?;
                        at = next;
                        usize::try_from(len).map_err(|_| format!("truncated field {field}"))?
                    }
                };
                let end = at.checked_add(size).filter(|&e| e <= buf.len()).ok_or_else(|| format!("truncated field {field}"))?;
                let bytes = buf[at..end].to_vec();
                at = end;
                PbVal::Bytes(bytes)
            }
            _ => return Err(format!("wire type {wire}")),
        };
        out.entry(field).or_default().push(val);
    }
    Ok(out)
}

fn pb_message(fields: &BTreeMap<u64, Vec<PbVal>>, number: u64) -> Result<BTreeMap<u64, Vec<PbVal>>, String> {
    match fields.get(&number).and_then(|vals| vals.last()) {
        Some(PbVal::Bytes(bytes)) => pb_fields(bytes),
        _ => Err(format!("no message at field {number}")),
    }
}

pub fn devin_status_request(token: &str, rand_hex: Option<&str>) -> Vec<u8> {
    let (client, version) = DEVIN_CLIENT;
    let rand = rand_hex.map(str::to_owned).unwrap_or_else(|| hex_encode(&random_bytes::<366>().unwrap_or([0u8; 366])));
    let mut inner = Vec::new();
    for (field, value) in [
        (1, client), (2, version), (3, token), (4, "en"), (5, std::env::consts::OS), (7, version), (12, client), (31, rand.as_str()),
    ] {
        inner.extend(pb_bytes(field, value.as_bytes()));
    }
    pb_bytes(1, &inner)
}

pub fn devin_status(body: &[u8]) -> Result<DevinStatus, String> {
    let plan_status = pb_message(&pb_message(&pb_fields(body)?, 1)?, 13)?;
    let plan = match pb_message(&plan_status, 1) {
        Ok(msg) => match msg.get(&2).and_then(|vals| vals.last()) {
            None => Some(String::new()),
            Some(PbVal::Bytes(b)) => std::str::from_utf8(b).ok().map(str::to_owned),
            Some(PbVal::Varint(_)) => None,
        },
        Err(_) => None,
    };
    let quota = |rem_f: u64, reset_f: u64| -> Option<(f64, f64)> {
        let reset = match plan_status.get(&reset_f).and_then(|v| v.last()) {
            Some(PbVal::Varint(r)) if *r > 0 => *r,
            _ => return None,
        };
        let left = match plan_status.get(&rem_f).and_then(|v| v.last()) {
            None => 0u64,
            Some(PbVal::Varint(l)) if *l <= QUOTA_PERCENT_MAX => *l,
            _ => return None,
        };
        Some((100.0 - left as f64, reset as f64))
    };
    Ok(DevinStatus { plan, daily: quota(14, 17), weekly: quota(15, 18) })
}


fn parse_digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() { return None; }
    bytes.iter().try_fold(0i64, |acc, &b| {
        b.is_ascii_digit().then(|| acc.checked_mul(10)?.checked_add(i64::from(b - b'0'))).flatten()
    })
}

fn valid_ymdhms(y: i64, m: i64, d: i64, hh: i64, mm: i64, ss: i64) -> bool {
    // A real day is one the one calendar (fleetd-infra time.rs) gives back unchanged.
    y >= 1 && (1..=12).contains(&m) && d >= 1 && fleetd_infra::time::civil_from_days(days_from_civil(y, m, d)) == (y, m, d)
        && (0..24).contains(&hh) && (0..60).contains(&mm) && (0..60).contains(&ss)
}

fn devin_line_epoch(line: &str) -> Option<f64> {
    let b = line.as_bytes();
    if b.len() >= 21 && b[0] == b'[' && b[20] == b']' && b[5] == b'-' && b[8] == b'-' && b[11] == b' ' && b[14] == b':' && b[17] == b':' {
        if let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) = (
            parse_digits(&b[1..5]), parse_digits(&b[6..8]), parse_digits(&b[9..11]),
            parse_digits(&b[12..14]), parse_digits(&b[15..17]), parse_digits(&b[18..20]),
        ) {
            if valid_ymdhms(y, m, d, hh, mm, ss) {
                let local = days_from_civil(y, m, d) * DAY_S + hh * 3600 + mm * 60 + ss;
                return Some(Zone::local().wall_to_utc(local) as f64);
            }
        }
        return None;
    }
    if b.len() >= 19 && b[..19].iter().all(u8::is_ascii) && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' {
        return UtcTimestamp::parse_iso_utc(&line[..19]).map(UtcTimestamp::as_unix_f64);
    }
    None
}

fn extract_auth_file(line: &str) -> Option<&str> {
    const NEEDLE: &str = "auth_file=";
    let mut from = 0usize;
    while let Some(rel) = line[from..].find(NEEDLE) {
        let start = from + rel + NEEDLE.len();
        let rest = &line[start..];
        let run_len = rest.bytes().take_while(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-')).count();
        let run = &rest[..run_len];
        if let Some(pos) = run.rfind(".json").filter(|&p| p >= 1) {
            return Some(&run[..pos + 5]);
        }
        from = start;
    }
    None
}

fn parse_reset_in_seconds(tail: &str) -> Option<i64> {
    let b = tail.as_bytes();
    let (mut i, mut total, mut matched) = (0usize, 0i64, false);
    while i < b.len() {
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() { i += 1; }
        if i == start || i >= b.len() || b[i] != b' ' { break; }
        let amount = parse_digits(&b[start..i])?;
        i += 1;
        let rem = &tail[i..];
        let (ulen, scale) = if rem.starts_with("day") { (3, DAY_S) } else if rem.starts_with("hour") { (4, 3600) }
            else if rem.starts_with("minute") { (6, 60) } else if rem.starts_with("second") { (6, 1) } else { return None };
        i += ulen + usize::from(b.get(i + ulen) == Some(&b's'));
        total = total.saturating_add(amount.saturating_mul(scale));
        matched = true;
        if b.get(i) == Some(&b' ') {
            i += 1;
            if b.get(i) == Some(&b'.') { return (total > 0).then_some(total); }
            continue;
        }
        return (b.get(i) == Some(&b'.') && total > 0).then_some(total);
    }
    (matched && b.get(i) == Some(&b'.') && total > 0).then_some(total)
}

pub fn devin_stated_reset(line: &str, at: f64) -> Option<f64> {
    if !at.is_finite() { return None; }
    let (mut clocks, mut stated): (Vec<f64>, BTreeSet<(u32, u32)>) = (Vec::new(), BTreeSet::new());
    let mut from = 0usize;
    while let Some(rel) = line[from..].find("(at ") {
        let start = from + rel + 4;
        from = start;
        let mut rest = &line[start..];
        let rb = rest.as_bytes();
        if rb.len() >= 6 && rb[0].is_ascii_uppercase() && rb[1].is_ascii_lowercase() && rb[2].is_ascii_lowercase() && rb[3] == b' ' && rb[4].is_ascii_digit() {
            if rb.len() >= 7 && rb[5].is_ascii_digit() && rb[6] == b' ' { rest = &rest[7..]; } else if rb[5] == b' ' { rest = &rest[6..]; }
        }
        let rb = rest.as_bytes();
        if rb.len() >= 10 && rb[2] == b':' && &rb[5..10] == b" UTC)" {
            if let (Some(h), Some(m)) = (parse_digits(&rb[0..2]), parse_digits(&rb[3..5])) {
                if (0..24).contains(&h) && (0..60).contains(&m) { stated.insert((h as u32, m as u32)); }
            }
        }
    }
    if stated.len() > 1 { return None; }
    if let Some(&(hour, minute)) = stated.iter().next() {
        if !(-1e15..=1e15).contains(&at) { return None; }
        let day_start = (at.floor() as i64).div_euclid(DAY_S).checked_mul(DAY_S)?;
        let reset_i = day_start
            .checked_add(i64::from(hour) * 3600)?
            .checked_add(i64::from(minute) * 60)?;
        let mut reset = reset_i as f64;
        if reset <= at { reset += DAY_S as f64; }
        clocks.push(reset);
    }
    const RESET_IN: &str = "Your limit will reset in ";
    let mut from_in = 0usize;
    while let Some(rel) = line[from_in..].find(RESET_IN) {
        let start = from_in + rel + RESET_IN.len();
        from_in = start;
        if let Some(secs) = parse_reset_in_seconds(&line[start..]) {
            clocks.push(at + secs as f64);
            break;
        }
    }
    if clocks.is_empty() || (clocks.len() > 1 && (clocks[0] - clocks[1]).abs() > 60.0) { None } else { Some(clocks[0]) }
}

pub fn devin_free_refusal(line: &str) -> Option<(f64, f64)> {
    if !DEVIN_REFUSAL_LEADS.iter().any(|lead| line.contains(lead)) { return None; }
    let at = devin_line_epoch(line)?;
    Some((at, devin_stated_reset(line, at)?))
}

struct FreeSource {
    path: PathBuf,
    auth_files: Option<Vec<String>>,
    gzip: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GzStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl GzStamp {
    #[cfg(unix)]
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }

    #[cfg(not(unix))]
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        let (mtime_sec, mtime_nsec) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, i64::from(d.subsec_nanos())));
        Self { dev: 0, ino: 0, len: meta.len(), mtime_sec, mtime_nsec }
    }
}

#[derive(Clone, Copy, Debug)]
struct GzCacheEntry {
    stamp: GzStamp,
    latest: Option<(f64, f64)>,
    last_used: u64,
}

impl HeapSize for GzCacheEntry {
    fn heap_bytes(&self) -> usize {
        0
    }
}

#[derive(Default)]
struct GzCache {
    tick: u64,
    entries: HashMap<PathBuf, GzCacheEntry>,
}

impl GzCache {
    fn lookup(&mut self, path: &Path, stamp: GzStamp) -> Option<Option<(f64, f64)>> {
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        Some(entry.latest)
    }

    fn store(&mut self, path: PathBuf, stamp: GzStamp, latest: Option<(f64, f64)>, now: f64) {
        if !self.entries.contains_key(&path) && self.entries.len() >= GZ_CACHE_MAX {
            if now.is_finite() && now > 0.0 {
                self.entries.retain(|_, e| (now - e.stamp.mtime_sec as f64) <= DEVIN_FREE_EVIDENCE_S);
            }
            while self.entries.len() >= GZ_CACHE_MAX {
                let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| k.clone()) else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let last_used = self.tick;
        self.entries.insert(path, GzCacheEntry { stamp, latest, last_used });
    }
}

static GZ_CACHE: OnceLock<Mutex<GzCache>> = OnceLock::new();

fn gz_cache() -> &'static Mutex<GzCache> {
    GZ_CACHE.get_or_init(|| Mutex::new(GzCache::default()))
}

/// Heap census reading for the stat-keyed `.log.gz` refusal scan cache.
pub(crate) fn gz_cache_census() -> Reading {
    let reading = Reading::new("planner.moneyread.gz_cache", "moneyread.rs:GZ_CACHE", "GZ_CACHE_MAX")
        .bound(GZ_CACHE_MAX);
    match GZ_CACHE.get() {
        Some(cache) => reading.read(cache, |r, held| r.of(held.entries.len(), &held.entries)),
        None => reading.entries(0).bytes(0),
    }
}

fn log_tail(path: &Path) -> Option<Vec<String>> {
    match read_no_follow(path, DEVIN_LOG_TAIL, true) {
        Ok((bytes, _)) => Some(String::from_utf8_lossy(&bytes).lines().map(str::to_owned).collect()),
        Err(_) => None,
    }
}

fn gz_tail_with_meta(path: &Path, max_decompressed: usize) -> Option<(Vec<String>, GzStamp)> {
    let (bytes, _, meta) = read_no_follow_meta(path, DEVIN_GZ_MAX as u64, false).ok()?;
    let tail = gz::decompress_tail(&bytes, DEVIN_LOG_TAIL as usize, max_decompressed).ok()?;
    let lines = String::from_utf8_lossy(&tail).lines().map(str::to_owned).collect();
    Some((lines, GzStamp::from_meta(&meta)))
}

fn gz_tail(path: &Path) -> Option<Vec<String>> {
    gz_tail_with_meta(path, DEVIN_GZ_MAX).map(|(lines, _)| lines)
}

fn scan_refusal_lines(lines: &[String], auth_files: Option<&[String]>) -> Option<(f64, f64)> {
    let mut latest: Option<(f64, f64)> = None;
    for line in lines {
        if !DEVIN_REFUSAL_LEADS.iter().any(|lead| line.contains(lead)) { continue; }
        if let Some(names) = auth_files {
            let Some(named) = extract_auth_file(line) else { continue };
            if !names.iter().any(|n| n.as_str() == named) { continue; }
        }
        if let Some(refusal) = devin_free_refusal(line).filter(|r| latest.is_none_or(|prev| r.0 > prev.0)) {
            latest = Some(refusal);
        }
    }
    latest
}

fn gz_scan_cached(path: &Path, now: f64) -> Option<Option<(f64, f64)>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let stamp = GzStamp::from_meta(&meta);
    if let Ok(mut cache) = gz_cache().lock() {
        if let Some(cached) = cache.lookup(path, stamp) {
            return Some(cached);
        }
    }
    let (lines, fd_stamp) = gz_tail_with_meta(path, DEVIN_GZ_MAX)?;
    let latest = scan_refusal_lines(&lines, None);
    if let Ok(mut cache) = gz_cache().lock() {
        cache.store(path.to_path_buf(), fd_stamp, latest, now);
    }
    Some(latest)
}

fn devin_free_window(sources: &[FreeSource], now: f64) -> Value {
    let mut window = json!({"label": DEVIN_FREE, "seconds": DEVIN_FREE_WINDOW_S, "used_percent": Value::Null,
                            "reset_at": Value::Null, "unit": "requests", "source": "measured", "kind": RATE_LIMIT_KIND});
    let (mut read, mut latest): (bool, Option<(f64, f64)>) = (false, None);
    for source in sources {
        let found = if source.gzip && source.auth_files.is_none() {
            let Some(hit) = gz_scan_cached(&source.path, now) else { continue };
            hit
        } else {
            let Some(lines) = (if source.gzip { gz_tail(&source.path) } else { log_tail(&source.path) }) else { continue };
            scan_refusal_lines(&lines, source.auth_files.as_deref())
        };
        read = true;
        if let Some(refusal) = found.filter(|r| latest.is_none_or(|prev| r.0 > prev.0)) {
            latest = Some(refusal);
        }
    }
    if !read { return window; }
    if let Some((at, reset)) = latest.filter(|&(_, reset)| reset > now) {
        window["used_percent"] = json!(100.0);
        window["reset_at"] = json!(reset);
        window["seconds"] = json!((reset - at).max(FREE_WINDOW_MIN_S));
        return window;
    }
    window["used_percent"] = json!(0.0);
    window
}


fn account_digest(identity: &str) -> String {
    sha256_hex(identity.as_bytes())[..8].to_owned()
}

fn scalar_text(v: Option<&Value>) -> Option<String> {
    match v { Some(Value::String(s)) if !s.is_empty() => Some(s.clone()), Some(Value::Number(n)) => Some(n.to_string()), _ => None }
}

struct SeatMeta {
    family: String,
    model: Option<String>,
    upstream_model: Option<String>,
}

fn seat_meta(register: &BTreeMap<String, Seat>, dirname: &str) -> SeatMeta {
    let mut meta = SeatMeta { family: dirname.to_owned(), model: None, upstream_model: None };
    let Some(rec) = register.get(dirname).and_then(|seat| seat.record.as_ref()) else { return meta };
    let text = |k: &str| rec.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    if let Some(fam) = text("family") { meta.family = fam; }
    meta.model = text("model");
    meta.upstream_model = text("upstream_model");
    meta
}

fn read_devin_record(path: &Path) -> Option<Value> {
    let bytes = match read_no_follow(path, RECORD_MAX_BYTES, false) { Ok((b, _)) => b, Err(_) => return None };
    let record: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = record.as_object()?;
    if obj.get("disabled") == Some(&Value::Bool(true)) { return None; }
    if !obj.get("type").and_then(Value::as_str).unwrap_or("").trim().eq_ignore_ascii_case("devin") { return None; }
    let token = obj.get("session_token").and_then(Value::as_str).filter(|s| !s.is_empty())
        .or_else(|| obj.get("api_key").and_then(Value::as_str).filter(|s| !s.is_empty()))?;
    (!token.chars().any(char::is_whitespace) && !token.contains('\0')).then_some(record)
}

fn devin_token(record: &Value) -> &str {
    record.get("session_token").and_then(Value::as_str).filter(|s| !s.is_empty())
        .or_else(|| record.get("api_key").and_then(Value::as_str)).unwrap_or("")
}

fn devin_identity(record: &Value) -> (String, bool) {
    let (org, uid) = (scalar_text(record.get("org_id")).unwrap_or_default(), scalar_text(record.get("user_id")).unwrap_or_default());
    if org.is_empty() && uid.is_empty() { (format!("devin-token:{}", devin_token(record)), false) } else { (format!("devin:{org}:{uid}"), true) }
}

struct DevinRecordRow {
    record: Value,
    identity: String,
    proven: bool,
}

struct DevinSeat {
    family: String,
    model: Option<String>,
    upstream_model: Option<String>,
    dir: PathBuf,
    records: BTreeMap<String, DevinRecordRow>,
}

impl DevinSeat {
    fn model(&self) -> Option<&str> {
        self.model.as_deref().or(self.upstream_model.as_deref())
    }
}

fn sorted_dir_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    names
}

fn devin_seats(seats_root: &Path, register: &BTreeMap<String, Seat>) -> BTreeMap<String, DevinSeat> {
    let mut out = BTreeMap::new();
    for entry in sorted_dir_names(seats_root) {
        let seat_dir = seats_root.join(&entry);
        let auth = seat_dir.join("auth");
        let mut records = BTreeMap::new();
        for name in sorted_dir_names(&auth) {
            if !name.ends_with(".json") { continue; }
            if let Some(record) = read_devin_record(&auth.join(&name)) {
                let (identity, proven) = devin_identity(&record);
                records.insert(name, DevinRecordRow { record, identity, proven });
            }
        }
        if !records.is_empty() {
            let meta = seat_meta(register, &entry);
            out.insert(entry, DevinSeat { family: meta.family, model: meta.model, upstream_model: meta.upstream_model, dir: seat_dir, records });
        }
    }
    out
}

pub(crate) fn free_model_is(model: Option<&str>, word: &str) -> bool {
    let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) else { return false };
    let (m_low, w_low) = (m.to_ascii_lowercase(), word.trim().to_ascii_lowercase());
    if w_low.is_empty() { return false; }
    if w_low.contains('/') { m_low == w_low } else { m_low == w_low || m_low.rsplit('/').next() == Some(w_low.as_str()) }
}

fn devin_free_seat(words: &[String], family: &str, model: Option<&str>, day: &str) -> bool {
    for word in words {
        let (name, until) = word.split_once('=').map_or((word.trim(), ""), |(n, u)| (n.trim(), u.trim()));
        if name != family && !free_model_is(model, name) { continue; }
        return until.is_empty() || day <= until;
    }
    false
}

fn devin_free_split(seats: &BTreeMap<String, DevinSeat>, identity: &str, free: &dyn Fn(&str, Option<&str>) -> bool) -> (Vec<String>, Vec<String>) {
    let mut family_free: BTreeMap<&str, bool> = BTreeMap::new();
    for seat in seats.values() {
        *family_free.entry(seat.family.as_str()).or_insert(true) &= free(&seat.family, seat.model());
    }
    let (mut fams, mut names): (BTreeSet<String>, BTreeSet<String>) = (BTreeSet::new(), BTreeSet::new());
    for (dirname, seat) in seats {
        if seat.records.values().any(|r| r.identity == identity) && free(&seat.family, seat.model()) {
            names.insert(dirname.clone());
            if family_free.get(seat.family.as_str()).copied().unwrap_or(false) { fams.insert(seat.family.clone()); }
        }
    }
    (fams.into_iter().collect(), names.into_iter().collect())
}

fn devin_free_sources(seats: &BTreeMap<String, DevinSeat>, identity: &str, free: &dyn Fn(&str, Option<&str>) -> bool, now: f64) -> Vec<FreeSource> {
    let mut out = Vec::new();
    for seat in seats.values() {
        if !free(&seat.family, seat.model()) { continue; }
        let names: Vec<String> = seat.records.iter().filter(|(_, r)| r.identity == identity).map(|(n, _)| n.clone()).collect();
        if !names.is_empty() {
            out.push(FreeSource { path: seat.dir.join("proxy.log"), auth_files: Some(names), gzip: false });
        }
        let ids: BTreeSet<&str> = seat.records.values().map(|r| r.identity.as_str()).collect();
        if ids.len() == 1 && ids.contains(identity) {
            let logs = seat.dir.join("devin-cli").join("devin").join("cli").join("logs");
            for name in sorted_dir_names(&logs) {
                let path = logs.join(&name);
                if name.ends_with(".log") {
                    out.push(FreeSource { path, auth_files: None, gzip: false });
                } else if name.ends_with(".log.gz") {
                    let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).is_some_and(|d| now - d.as_secs_f64() <= DEVIN_FREE_EVIDENCE_S);
                    if fresh { out.push(FreeSource { path, auth_files: None, gzip: true }); }
                }
            }
        }
    }
    out
}

struct KimiAccount {
    key: String,
    families: BTreeSet<String>,
}

fn kimi_accounts(seats_root: &Path, register: &BTreeMap<String, Seat>) -> BTreeMap<String, KimiAccount> {
    let mut out: BTreeMap<String, KimiAccount> = BTreeMap::new();
    for entry in sorted_dir_names(seats_root) {
        let seat_dir = seats_root.join(&entry);
        if std::fs::symlink_metadata(seat_dir.join(OLD_DOWN)).is_ok() { continue; }
        let raw = match read_no_follow(&seat_dir.join("config.yaml"), RECORD_MAX_BYTES, false) { Ok((b, _)) => b, Err(_) => continue };
        let Ok(text) = String::from_utf8(raw) else { continue };
        let family = seat_meta(register, &entry).family;
        for block in provider_blocks(&text) {
            if block.base_url.as_deref().map(|u| u.trim_end_matches('/')) != Some(KIMI_CODE_ENDPOINT) { continue; }
            for raw_key in block.api_keys {
                let key = raw_key.trim();
                if key.is_empty() || key.contains('\0') { continue; }
                let acct = account_digest(&format!("kimi-code:{key}"));
                let slot = out.entry(acct).or_insert_with(|| KimiAccount { key: key.to_owned(), families: BTreeSet::new() });
                slot.families.insert(family.clone());
            }
        }
    }
    out
}


fn kimi_int(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Bool(_) => None,
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite() && (i64::MIN as f64..=i64::MAX as f64).contains(f)).map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_kimi_iso(raw: &str) -> Option<f64> {
    let mut text = raw.to_owned();
    if text.is_char_boundary(10) && text.as_bytes().get(10) == Some(&b' ') { text.replace_range(10..11, "T"); }
    let after_t = text.get(11..)?;
    if !(after_t.ends_with(['Z', 'z']) || after_t.contains(['+', '-'])) { return None; }
    if let Some(dot) = text.find('.') {
        let frac = text[dot + 1..].bytes().take_while(u8::is_ascii_digit).count();
        if frac > ISO_FRAC_DIGITS_MAX { text.replace_range(dot + 1 + ISO_FRAC_DIGITS_MAX..dot + 1 + frac, ""); }
    }
    UtcTimestamp::parse_rfc3339(&text).or_else(|| UtcTimestamp::parse_iso_utc(&text)).map(UtcTimestamp::as_unix_f64)
}

fn kimi_reset(item: &Map<String, Value>, now: f64) -> Option<f64> {
    for key in ["reset_at", "resetAt", "reset_time", "resetTime"] {
        if let Some(v) = item.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) { return parse_kimi_iso(v); }
    }
    for key in ["reset_in", "resetIn", "ttl"] {
        if let Some(secs) = kimi_int(item.get(key)).filter(|&s| s != 0) { return Some(now + secs as f64); }
    }
    None
}

fn kimi_seconds(window: &Map<String, Value>) -> Option<i64> {
    let duration = kimi_int(window.get("duration")).filter(|&d| d > 0)?;
    let unit = window.get("timeUnit").and_then(Value::as_str).unwrap_or("").to_ascii_uppercase();
    let scale = if unit.contains("MINUTE") { 60 } else if unit.contains("HOUR") { 3600 } else if unit.contains("DAY") { DAY_S } else { return None };
    duration.checked_mul(scale)
}

fn kimi_window(item: &Map<String, Value>, window: &Map<String, Value>, seconds: Option<i64>, now: f64) -> Value {
    let limit = kimi_int(item.get("limit"));
    let used = kimi_int(item.get("used")).or_else(|| limit.zip(kimi_int(item.get("remaining"))).map(|(l, r)| l.saturating_sub(r)));
    let reset = kimi_reset(item, now);
    let percent = match (limit, used) { (Some(l), Some(u)) if l > 0 => Some(100.0 * (u.clamp(0, l) as f64) / (l as f64)), _ => None };
    let valid = reset.is_some_and(|r| r > now);
    let label = match seconds {
        Some(18_000) => "5h".to_owned(),
        Some(604_800) => "7d".to_owned(),
        Some(s) => format!("{s}s"),
        None => scalar_text(item.get("name")).or_else(|| scalar_text(item.get("title")))
            .or_else(|| scalar_text(window.get("scope"))).unwrap_or_else(|| "?".to_owned()),
    };
    let why = if percent.is_none() { Some("quota-value") } else if reset.is_none() { Some("quota-reset") }
        else if !valid { Some("quota-expired") } else if seconds.is_none() { Some("period-unknown") } else { None };
    let mut out = json!({"label": label, "seconds": seconds, "used_percent": percent.filter(|_| seconds.is_some() && valid),
                         "reset_at": reset, "unit": "percent", "source": "measured"});
    if let Some(w) = why { out["error"] = json!(w); }
    if let Some(r) = reset { out["expires_at"] = json!(r); }
    if seconds.is_none() {
        out["kind"] = json!("unclassified");
        if let Some(p) = percent.filter(|_| valid) { out["reported_used_percent"] = json!(p); }
    }
    out
}

pub fn kimi_usage(payload: Option<&Value>, now: f64) -> (&'static str, Option<&'static str>, Vec<Value>) {
    let Some(map) = payload.and_then(Value::as_object) else { return ("unread:schema", Some("schema"), Vec::new()) };
    let (empty, mut windows) = (Map::new(), Vec::new());
    for item in map.get("limits").and_then(Value::as_array).into_iter().flatten() {
        let Some(obj) = item.as_object() else { continue };
        let detail = obj.get("detail").and_then(Value::as_object).unwrap_or(obj);
        let win = obj.get("window").and_then(Value::as_object).unwrap_or(&empty);
        let secs = kimi_seconds(win).or_else(|| kimi_seconds(obj)).or_else(|| kimi_seconds(detail));
        windows.push(kimi_window(detail, win, secs, now));
    }
    if let Some(summary) = map.get("usage").and_then(Value::as_object).filter(|_| !windows.iter().any(|w| w["label"] == "7d")) {
        windows.push(kimi_window(summary, &empty, Some(7 * DAY_S), now));
    }
    if windows.is_empty() {
        return if !map.contains_key("usage") && !map.contains_key("limits") {
            ("unread:no-usage-data", Some("no-usage-data"), Vec::new())
        } else {
            ("unread:schema", Some("schema"), Vec::new())
        };
    }
    if windows.iter().any(|w| w["used_percent"].is_number()) { ("ok", None, windows) } else { ("unread:quota-unavailable", Some("quota-unavailable"), windows) }
}

// -- outbound HTTP via bounded curl -q with config on stdin (zero secrets on argv, zero redirects) --------------------

fn curl_quote(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for &b in bytes {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x0b => out.extend_from_slice(b"\\v"),
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

pub fn curl_send(req: &HttpRequest) -> Result<Vec<u8>, String> {
    let url_ok = (req.url.starts_with("http://") || req.url.starts_with("https://"))
        && !req.url.bytes().any(|b| b <= 0x20 || b == 0x7f);
    if !url_ok { return Err("network".into()); }
    let mut config = Vec::new();
    config.extend_from_slice(b"url = ");
    curl_quote(&mut config, req.url.as_bytes());
    config.push(b'\n');
    for (name, value) in &req.headers {
        if name.bytes().chain(value.bytes()).any(|b| matches!(b, 0 | b'\r' | b'\n')) { return Err("network".into()); }
        let line = if value.is_empty() { format!("{name}:") } else { format!("{name}: {value}") };
        config.extend_from_slice(b"header = ");
        curl_quote(&mut config, line.as_bytes());
        config.push(b'\n');
    }
    if let Some(body) = &req.body {
        if body.contains(&0) { return Err("network".into()); }
        config.extend_from_slice(b"data-binary = ");
        curl_quote(&mut config, body);
        config.push(b'\n');
    }
    let max_time = TIMEOUT_S.to_string();
    let mut cmd = Command::new("curl");
    cmd.args(["-q", "--silent", "--show-error", "--globoff", "--noproxy", "*", "--proto", "=http,https", "--max-time", &max_time, "--write-out", "\n%{http_code}", "--config", "-"]);
    for var in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] { cmd.env_remove(var); }
    let got = capped(&mut cmd, Some(&config), Duration::from_secs(TIMEOUT_S) + CHILD_GRACE, MAX_BODY + 16).map_err(|_| "network".to_owned())?;
    if !got.ok() { return Err("network".into()); }
    let pos = got.out.iter().rposition(|&b| b == b'\n').ok_or_else(|| "network".to_owned())?;
    let code: u16 = std::str::from_utf8(&got.out[pos + 1..]).ok().and_then(|s| s.trim().parse().ok()).ok_or_else(|| "network".to_owned())?;
    let body = &got.out[..pos];
    match code {
        200..=299 => Ok(body[..body.len().min(MAX_BODY)].to_vec()),
        401 | 403 => Err("auth".into()),
        429 => Err("rate".into()),
        300..=399 => Err("http-3xx".into()),
        c => Err(format!("http-{c}")),
    }
}


struct ProbeResult {
    status: String,
    error: Option<String>,
    plan: Option<String>,
    windows: Vec<Value>,
}

fn unread_probe(failure: String) -> ProbeResult {
    ProbeResult { status: format!("unread:{failure}"), error: Some(failure), plan: None, windows: Vec::new() }
}

fn probe_devin(token: &str, free_logs: &[FreeSource], now: f64, send: &SendFn) -> ProbeResult {
    let req = HttpRequest {
        url: DEVIN_URL.into(),
        headers: vec![
            ("Authorization".into(), format!("Basic {token}-{token}")),
            ("Connect-Protocol-Version".into(), "1".into()),
            ("Content-Type".into(), "application/proto".into()),
            ("Accept".into(), "*/*".into()),
            ("User-Agent".into(), String::new()),
        ],
        body: Some(devin_status_request(token, None)),
    };
    let body = match send(&req) { Ok(b) => b, Err(f) => return unread_probe(f) };
    let Ok(status) = devin_status(&body) else { return unread_probe("schema".into()) };
    let paid = |label: &str, seconds: i64, quota: Option<(f64, f64)>| {
        let (used, reset) = quota.map_or((None, None), |(u, r)| (Some(u), Some(r)));
        json!({"label": label, "seconds": seconds, "used_percent": used, "reset_at": reset, "unit": "percent", "source": "measured"})
    };
    ProbeResult {
        status: "ok".into(),
        error: None,
        plan: status.plan,
        windows: vec![paid(DEVIN_DAY, DAY_S, status.daily), paid(DEVIN_WEEK, 7 * DAY_S, status.weekly), devin_free_window(free_logs, now)],
    }
}

fn probe_kimi(key: &str, now: f64, send: &SendFn) -> ProbeResult {
    let req = HttpRequest {
        url: format!("{KIMI_CODE_ENDPOINT}/usages"),
        headers: vec![("Authorization".into(), format!("Bearer {key}")), ("Accept".into(), "application/json".into())],
        body: None,
    };
    let body = match send(&req) { Ok(b) => b, Err(f) => return unread_probe(f) };
    let payload: Option<Value> = serde_json::from_slice(&body).ok();
    let (status, error, windows) = kimi_usage(payload.as_ref(), now);
    ProbeResult { status: status.to_owned(), error: error.map(str::to_owned), plan: None, windows }
}

fn build_record(reader: &str, account: &str, families: &BTreeSet<String>, probe: &ProbeResult, now: f64) -> Value {
    let fams: Vec<&str> = families.iter().map(String::as_str).collect();
    json!({"reader": reader, "account": account, "families": fams, "status": probe.status, "error": probe.error,
           "measured_at": now, "windows": probe.windows, "rows": {}, "scopes": {}})
}

fn history_row(rec: &Value, now: f64) -> Value {
    let ts = UtcTimestamp::from_unix_parts(now.floor() as i64, 0)
        .map(UtcTimestamp::format_utc_seconds).unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
    let stamp = if ts.len() >= 16 { format!("{}:00Z", &ts[..16]) } else { ts };
    let gauges: Vec<Value> = rec["windows"].as_array().into_iter().flatten().filter_map(|w| {
        let obj = w.as_object()?;
        let util = obj.get("used_percent").filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite()).map(|u| u / 100.0);
        let source = obj.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("measured");
        Some(json!({"label": obj.get("label").cloned().unwrap_or(Value::Null), "utilization": util,
                    "reset": obj.get("reset_at").cloned().unwrap_or(Value::Null), "source": source}))
    }).collect();
    let (reader, account) = (rec["reader"].as_str().unwrap_or(""), rec["account"].as_str().unwrap_or(""));
    let mut row = json!({"id": format!("{reader}:{account}:{stamp}"), "provider": reader, "account": account, "plan_epoch": Value::Null,
                         "probed_at": stamp, "status": rec.get("status").cloned().unwrap_or(Value::Null), "source": "measured",
                         "gauges": gauges, "expires_at": Value::Null});
    if let Some(plan) = rec.get("plan").and_then(Value::as_str).filter(|p| !p.is_empty()) { row["plan"] = json!(plan); }
    row
}

fn read_snapshot_carried(path: &Path) -> Vec<Value> {
    let bytes = match read_no_follow(path, SNAPSHOT_MAX_BYTES, false) { Ok((b, _)) => b, Err(_) => return Vec::new() };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return Vec::new() };
    if !py_eq_int(doc.get("v"), SNAPSHOT_VERSION as i64) { return Vec::new(); }
    doc.get("readings").and_then(Value::as_array).into_iter().flatten()
        .filter(|r| !r.get("reader").and_then(Value::as_str).is_some_and(|rd| OWNED.contains(&rd)))
        .cloned().collect()
}

fn load_register(root: &Path, s: &Settings, seats_root: &Path) -> BTreeMap<String, Seat> {
    let mut reg = read_register_with_front(root, s).unwrap_or_default();
    if seats_root != s.path(root, "planner.seats_dir") {
        if let Ok(extra) = read_register(seats_root, s) { reg.extend(extra); }
    }
    reg
}

struct DevinDiscovered {
    record: Value,
    identity: String,
    proven: bool,
    families: BTreeSet<String>,
}

fn collect(root: &Path, s: &Settings, seats_root: &Path, now: f64, send: &SendFn) -> Vec<Value> {
    let register = load_register(root, s, seats_root);
    let free_words = s.words("evenpace.devin_free_families");
    let day = UtcTimestamp::from_unix_parts(now.floor() as i64, 0).map(UtcTimestamp::format_utc_date).unwrap_or_default();
    let free = |family: &str, model: Option<&str>| devin_free_seat(&free_words, family, model, &day);

    let seats = devin_seats(seats_root, &register);
    let mut devin_accts: BTreeMap<String, DevinDiscovered> = BTreeMap::new();
    for seat in seats.values() {
        for row in seat.records.values() {
            let slot = devin_accts.entry(account_digest(&row.identity)).or_insert_with(|| DevinDiscovered {
                record: row.record.clone(), identity: row.identity.clone(), proven: row.proven, families: BTreeSet::new(),
            });
            slot.families.insert(seat.family.clone());
        }
    }

    let mut records = Vec::new();
    for (account, entry) in devin_accts {
        let free_logs = devin_free_sources(&seats, &entry.identity, &free, now);
        let (free_families, free_seats) = devin_free_split(&seats, &entry.identity, &free);
        let probe = probe_devin(devin_token(&entry.record), &free_logs, now, send);
        let mut rec = build_record(DEVIN_READER, &account, &entry.families, &probe, now);
        rec["plan"] = json!(probe.plan);
        rec["plan_member"] = json!(format!("devin:{}", sha256_hex(entry.identity.as_bytes())));
        rec["plan_proven"] = json!(entry.proven);
        rec["free_families"] = json!(free_families);
        rec["free_seats"] = json!(free_seats);
        // Every seat on the account, so the paid meter names its own seats beside the free ones (one account, two meters).
        rec["seats"] = json!(seats.iter().filter(|(_, s)| s.records.values().any(|r| r.identity == entry.identity))
            .map(|(name, _)| name.clone()).collect::<Vec<_>>());
        records.push(rec);
    }
    for (account, entry) in kimi_accounts(seats_root, &register) {
        let probe = probe_kimi(&entry.key, now, send);
        records.push(build_record(KIMI_READER, &account, &entry.families, &probe, now));
    }
    records
}

pub fn refresh(root: &Path, now: Option<f64>, seats_root: Option<&Path>, send: &SendFn) -> Result<RefreshSummary, String> {
    let s = Settings::load(root)?;
    let now = now.unwrap_or_else(|| UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64));
    let seats_dir = seats_root.map(Path::to_path_buf).unwrap_or_else(|| s.path(root, "planner.seats_dir"));
    let records = collect(root, &s, &seats_dir, now, send);
    let snap_path = s.path(root, "planner.money_record");
    let mut readings = read_snapshot_carried(&snap_path);
    readings.extend(records.iter().cloned());
    write_record(&snap_path, &json!({"v": SNAPSHOT_VERSION, "ts": now, "readings": readings}))?;
    let rows: Vec<Value> = records.iter().map(|r| history_row(r, now)).collect();
    append_lines(&root.join("money-history.jsonl"), &rows, true)?;
    Ok(RefreshSummary { readers: OWNED.len(), accounts: records.len(), appended: rows.len() })
}

// -- duty 5 clock body (worker thread off the bones clock) ------------------------------------------------------------

#[derive(Default)]
struct WorkerState {
    in_flight: bool,
    completed: Option<Result<RefreshSummary, String>>,
}

/// Duty 10's `timer:pass:moneyread` clock body: runs `refresh` on a worker thread off duty 5's clock.
pub struct Pass {
    root: PathBuf,
    send: SendFn,
    state: Arc<Mutex<WorkerState>>,
    worker: Option<JoinHandle<()>>,
}

impl Pass {
    pub fn new(root: &Path, send: SendFn) -> Pass {
        Pass { root: root.to_path_buf(), send, state: Arc::new(Mutex::new(WorkerState::default())), worker: None }
    }
}

fn safe_interval(s: &Settings) -> Duration {
    let raw = s.number("moneyread.interval_s").unwrap_or(1800.0);
    let secs = if raw.is_finite() { raw.clamp(1.0, 86_400.0) } else { 1800.0 };
    fleetd_infra::time::safe_duration_secs(secs)
}

/// The worker poll cadence (moneyread.poll_s): how soon a pass looks again while a probe is in flight or was just
/// spawned, clamped to the catalog's law like safe_interval.
fn safe_poll(s: &Settings) -> Duration {
    let raw = s.number("moneyread.poll_s").unwrap_or(1.0);
    let secs = if raw.is_finite() { raw.clamp(1.0, 60.0) } else { 1.0 };
    fleetd_infra::time::safe_duration_secs(secs)
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(SETTINGS_RETRY);
                return Outcome::Failed(why);
            }
        };
        let interval = safe_interval(&s);
        let poll = safe_poll(&s);
        if !s.flag("moneyread.enabled") {
            ctx.wake_in(interval);
            return Outcome::Unchanged;
        }
        let finished = {
            let Ok(mut guard) = self.state.lock() else {
                ctx.wake_in(interval);
                return Outcome::Failed("moneyread worker state lock poisoned".into());
            };
            if guard.in_flight {
                ctx.wake_in(poll);
                return Outcome::Unchanged;
            }
            guard.completed.take()
        };
        if let Some(res) = finished {
            if let Some(handle) = self.worker.take() { let _ = handle.join(); }
            ctx.wake_in(interval);
            return match res {
                Ok(sum) => {
                    ctx.emit("moneyread", "money", json!({"readers": sum.readers, "accounts": sum.accounts, "appended": sum.appended}));
                    Outcome::Changed
                }
                Err(why) => Outcome::Failed(why),
            };
        }
        if let Some(handle) = self.worker.take() { let _ = handle.join(); }
        {
            let Ok(mut guard) = self.state.lock() else {
                ctx.wake_in(interval);
                return Outcome::Failed("moneyread worker state lock poisoned".into());
            };
            guard.in_flight = true;
        }
        let (root, send, state_bg) = (self.root.clone(), Arc::clone(&self.send), Arc::clone(&self.state));
        match std::thread::Builder::new().name("moneyread".into()).spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("moneyread", || refresh(&root, Some(now), None, &send))))
                .unwrap_or_else(|_| Err("moneyread worker panicked".into()));
            if let Ok(mut guard) = state_bg.lock() {
                guard.completed = Some(res);
                guard.in_flight = false;
            }
        }) {
            Ok(handle) => {
                self.worker = Some(handle);
                ctx.wake_in(poll);
                Outcome::Unchanged
            }
            Err(e) => {
                if let Ok(mut guard) = self.state.lock() { guard.in_flight = false; }
                ctx.wake_in(interval);
                Outcome::Failed(format!("moneyread worker thread did not start ({e})"))
            }
        }
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn devin_stated_reset_handles_non_finite_and_extreme_epoch() {
        let line = "Your limit will reset (at 23:00 UTC)";
        assert!(devin_stated_reset(line, f64::NAN).is_none());
        assert!(devin_stated_reset(line, f64::INFINITY).is_none());
        assert!(devin_stated_reset(line, 1e20).is_none());
    }

    #[test]
    fn kimi_usage_does_not_overflow_on_extreme_limit_minus_remaining() {
        let payload = json!({
            "limits": [{
                "window": {"duration": 5, "timeUnit": "TIME_UNIT_HOUR"},
                "detail": {
                    "limit": i64::MAX,
                    "remaining": -1,
                    "resetTime": "2099-01-01T00:00:00Z"
                }
            }]
        });
        let (status, _, windows) = kimi_usage(Some(&payload), 1_700_000_000.0);
        assert_eq!(status, "ok");
        assert_eq!(windows.len(), 1);
    }

    #[test]
    fn pass_run_does_not_panic_on_huge_interval_setting() {
        struct Probe {
            pass: Pass,
            tx: std::sync::mpsc::Sender<bool>,
        }
        impl Body for Probe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.pass.run(ctx)
                }));
                let ok = matches!(&res, Ok(Outcome::Unchanged));
                let _ = self.tx.send(ok);
                res.unwrap_or_else(|_| Outcome::Failed("panicked".into()))
            }
        }

        let dir = std::env::temp_dir().join(format!("g5-w2-moneyread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"moneyread.enabled": false, "moneyread.interval_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let loaded = Settings::load(&dir).expect("load the fixture settings");
        assert!(loaded.number("moneyread.interval_s").is_some_and(|secs| secs > u64::MAX as f64));
        assert!(!loaded.flag("moneyread.enabled"));

        let bones = fleetd_bones::Bones::start_in(&dir, &|_| None).expect("start the clock");
        let (tx, rx) = std::sync::mpsc::channel();
        let send: SendFn = Arc::new(|_| panic!("the disabled pass must not probe"));
        let pass = Pass::new(&dir, send);
        bones
            .mount(
                PASS_ID,
                fleetd_bones::clock::Mount {
                    inputs: vec![],
                    due_in: None,
                    at_start: true,
                    doc: "hardening w2 moneyread probe".into(),
                    body: Box::new(Probe { pass, tx }),
                },
            )
            .expect("mount the registered moneyread timer");
        let ok = rx.recv_timeout(Duration::from_secs(10)).expect("probe ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "moneyread Pass::run must not panic on huge moneyread.interval_s");
    }

    #[test]
    fn gz_tail_fails_closed_on_oversized_corrupt_and_symlink_and_caches_valid() {
        use std::io::Write;
        use std::os::unix::fs::symlink;
        use std::process::{Command, Stdio};

        fn mk_gz(input: &[u8]) -> Vec<u8> {
            let mut child = Command::new("gzip")
                .args(["-c", "-9"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn gzip");
            child.stdin.take().unwrap().write_all(input).expect("feed gzip");
            let out = child.wait_with_output().expect("wait gzip");
            assert!(out.status.success());
            out.stdout
        }

        let dir = std::env::temp_dir().join(format!("g5-gz-tail-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Oversized decompressed payload fails closed (zip-bomb guard).
        let big = vec![b'x'; 512 * 1024];
        let bomb_path = dir.join("bomb.log.gz");
        std::fs::write(&bomb_path, mk_gz(&big)).unwrap();
        assert!(
            gz_tail_with_meta(&bomb_path, 64 * 1024).is_none(),
            "decompressed payload exceeding max_decompressed must fail closed"
        );
        assert!(
            gz_tail_with_meta(&bomb_path, 512 * 1024).is_some(),
            "decompressed payload within bound must succeed"
        );

        // 2. Corrupt gzip fails closed.
        let bad_path = dir.join("bad.log.gz");
        std::fs::write(&bad_path, b"not-a-gzip-stream").unwrap();
        assert!(gz_tail(&bad_path).is_none());
        assert!(gz_scan_cached(&bad_path, 1_800_000_000.0).is_none());

        // 3. Symlink fails closed.
        let real_path = dir.join("real.log.gz");
        let line = b"2026-12-10T02:15:00Z Reached request rate limit. Your limit will reset in 30 minutes.\n";
        std::fs::write(&real_path, mk_gz(line)).unwrap();
        let link_path = dir.join("link.log.gz");
        symlink(&real_path, &link_path).unwrap();
        assert!(gz_tail(&link_path).is_none());
        assert!(gz_scan_cached(&link_path, 1_800_000_000.0).is_none());

        // 4. Valid file scans, populates bounded cache, and reports in census.
        let first = gz_scan_cached(&real_path, 1_800_000_000.0).expect("valid gz scan");
        assert!(first.is_some());
        let second = gz_scan_cached(&real_path, 1_800_000_001.0).expect("cached gz scan");
        assert_eq!(first, second);
        let census = crate::census_row::of("planner.moneyread.gz_cache", || vec![gz_cache_census()]);
        assert_eq!(census.bound, Some(GZ_CACHE_MAX));
        assert!(census.entries >= 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
