//! Append-only SLH-DSA-signed seat notary chain writer (`notary.jsonl`), matching the exact wire format
//! of the notary core (`notary.py` `Box`) and `fleetd-front/src/notary/chain.rs` (`Checker`).
//!
//! Used by `fleetd-hooks` so seats listed in `notary.seats` that run without a model proxy (no
//! `notary.enabled: true` in `<global>/seats/<seat>/config.yaml`) record hash-chained, SLH-DSA-signed
//! tool-call entries under `<global>/seats/<seat>/notary/notary.jsonl`.
//!
//! Every check fails closed: invalid seat names, symlinked seat/notary directories or files, unreadable
//! or corrupt `config.yaml`, missing or mismatched `box-key.json`, and corrupt or foreign-key logs
//! return an error or `Ok(None)` without writing unsigned or conflicting rows.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::crypto::{base64_encode, hex_decode_lower, hex_encode, random_bytes, sha256};
use crate::fs::{open_no_follow, read_no_follow, LockGuard};
use crate::pyjson::{self, PyJson};
use crate::slhdsa::{self, Param};

const HEAD_CTX: &[u8] = b"notary-head-v1";
const NOTARY_SUBDIR: &str = "notary";
const NOTARY_LOG_FILE: &str = "notary.jsonl";
const BOX_KEY_FILE: &str = "box-key.json";
const PROXY_CONFIG_FILE: &str = "config.yaml";
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_STEP: Duration = Duration::from_millis(5);
const MAX_KEY_BYTES: u64 = 1 << 20;
const MAX_CONFIG_BYTES: u64 = 16 << 20;
const MAX_SCAN_LINE_BYTES: usize = 16 << 20;
const TIP_CACHE_CAP: usize = 64;
const TAIL_HASH_BYTES: usize = 4096;

struct NotaryKey {
    param_name: String,
    param: Param,
    sk: Vec<u8>,
    pk_hex: String,
}

impl NotaryKey {
    fn load(path: &Path) -> io::Result<Option<Self>> {
        let bytes = match read_no_follow(path, MAX_KEY_BYTES, false) {
            Ok((b, _)) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "box-key.json is not UTF-8"))?;
        let doc = pyjson::loads(text)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json is not valid JSON"))?;
        let param_name = doc
            .get("param")
            .and_then(PyJson::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json missing param"))?
            .to_owned();
        let param = slhdsa::param(&param_name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json names unknown SLH-DSA param"))?;
        let sk_hex = doc
            .get("sk")
            .and_then(PyJson::as_str)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json missing sk"))?;
        let pk_hex = doc
            .get("pk")
            .and_then(PyJson::as_str)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json missing pk"))?;
        let sk = hex_decode_lower(sk_hex)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json sk is not lowercase hex"))?;
        let pk = hex_decode_lower(pk_hex)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "box-key.json pk is not lowercase hex"))?;
        if sk.len() != 4 * param.n || pk.len() != 2 * param.n {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "box-key.json key length mismatch"));
        }
        if sk[2 * param.n..] != pk[..] {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "box-key.json sk does not match pk"));
        }
        Ok(Some(Self {
            param_name,
            param,
            sk,
            pk_hex: pk_hex.to_owned(),
        }))
    }
}

/// SHAKE256-32 of a row's canonical JSON as lowercase hex (`notary.py::fingerprint` / `chain.rs::fingerprint`).
fn fingerprint_hex(row: &PyJson) -> String {
    let mut out = [0u8; 32];
    slhdsa::shake256(&[pyjson::dumps_canon(row).as_bytes()], &mut out);
    hex_encode(&out)
}

fn json_int(v: Option<&PyJson>) -> Option<i64> {
    match v? {
        PyJson::Int(d) => d.parse().ok(),
        PyJson::Float(f) if f.fract() == 0.0 && f.is_finite() => Some(*f as i64),
        _ => None,
    }
}

fn json_num(v: Option<&PyJson>) -> Option<f64> {
    match v? {
        PyJson::Int(d) => d.parse().ok(),
        PyJson::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn valid_seat_name(seat: &str) -> bool {
    !seat.is_empty() && seat != "." && seat != ".." && !seat.contains(['/', '\\', '\0'])
}

struct ProxyNotaryConfig {
    enabled: bool,
    log: Option<String>,
}

/// Parse the top-level `notary:` block from `<seat_dir>/config.yaml` without following symlinks.
/// `NotFound` answers `enabled: false, log: None`; any unreadable, symlinked, or non-UTF-8
/// `config.yaml` fails closed with `Err`.
fn parse_proxy_notary_config(seat_dir: &Path) -> io::Result<ProxyNotaryConfig> {
    let cfg = seat_dir.join(PROXY_CONFIG_FILE);
    let bytes = match read_no_follow(&cfg, MAX_CONFIG_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(ProxyNotaryConfig { enabled: false, log: None });
        }
        Err(e) => return Err(e),
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "UnicodeDecodeError"))?;
    let (mut inside, mut indent, mut enabled, mut log) = (false, None, false, None);
    for raw in text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')) {
        let pad = raw.len() - raw.trim_start().len();
        if pad == 0 {
            inside = raw.trim_end() == "notary:";
            continue;
        }
        if !inside || *indent.get_or_insert(pad) != pad {
            continue;
        }
        let Some((key, value)) = raw.trim().split_once(':') else { continue };
        let value = value.trim();
        let scalar = if value.starts_with('"') {
            serde_json::from_str::<String>(value).ok()
        } else {
            Some(value.trim_matches('\'').to_string())
        };
        match key.trim() {
            "enabled" => enabled = value == "true",
            "log" => log = scalar.filter(|s| !s.is_empty()),
            _ => {}
        }
    }
    Ok(ProxyNotaryConfig { enabled, log })
}

/// Resolved notary log path for a seat under `<seats_dir>/<seat>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatLog {
    /// Proxy config (`config.yaml` with `notary.enabled: true`) names this log path.
    Proxy(PathBuf),
    /// Non-proxy hook-recorded log at `<seats_dir>/<seat>/notary/notary.jsonl` (or its closed segments).
    NonProxy(PathBuf),
}

impl SeatLog {
    pub fn into_path(self) -> PathBuf {
        match self {
            Self::Proxy(p) | Self::NonProxy(p) => p,
        }
    }
}

/// Fail-closed error when resolving a seat's notary log path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatLogError {
    /// `<seat_dir>/config.yaml` could not be read or decoded.
    ProxyConfig(String),
    /// Seat notary directory, log, or segments failed symlink, file-type, readability, or ambiguity checks.
    NotaryLog(String),
}

fn io_error_type(e: &io::Error) -> String {
    use io::ErrorKind as K;
    if e.kind() == K::InvalidData {
        return e.to_string();
    }
    match e.kind() {
        K::NotFound => "FileNotFoundError",
        K::PermissionDenied => "PermissionError",
        K::IsADirectory => "IsADirectoryError",
        K::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
    .into()
}

fn same_regular_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
            return ma.file_type().is_file()
                && mb.file_type().is_file()
                && (ma.dev(), ma.ino()) == (mb.dev(), mb.ino());
        }
    }
    false
}

fn inspect_non_proxy_log(seat_dir: &Path) -> Result<Option<PathBuf>, SeatLogError> {
    let notary_dir = seat_dir.join(NOTARY_SUBDIR);
    match fs::symlink_metadata(&notary_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(SeatLogError::NotaryLog("notary directory is a symlink".into()));
        }
        Ok(_) => {
            return Err(SeatLogError::NotaryLog("notary path is not a directory".into()));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SeatLogError::NotaryLog(io_error_type(&e))),
    }
    let log_path = notary_dir.join(NOTARY_LOG_FILE);
    let segs = closed_segments(&log_path).map_err(|e| SeatLogError::NotaryLog(io_error_type(&e)))?;
    for seg in &segs {
        match fs::symlink_metadata(seg) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(SeatLogError::NotaryLog("notary segment is a symlink".into()));
            }
            Ok(_) => {
                return Err(SeatLogError::NotaryLog("notary segment is not a regular file".into()));
            }
            Err(e) => return Err(SeatLogError::NotaryLog(io_error_type(&e))),
        }
    }
    match fs::symlink_metadata(&log_path) {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(log_path)),
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(SeatLogError::NotaryLog("notary log is a symlink".into()))
        }
        Ok(meta) if meta.file_type().is_dir() => {
            Err(SeatLogError::NotaryLog("IsADirectoryError".into()))
        }
        Ok(_) => Err(SeatLogError::NotaryLog("notary log is not a regular file".into())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok((!segs.is_empty()).then_some(log_path))
        }
        Err(e) => Err(SeatLogError::NotaryLog(io_error_type(&e))),
    }
}

/// Resolve `<seats_dir>/<seat>`'s notary log path for both proxy seats (`config.yaml` `notary.enabled: true`)
/// and hook-recorded non-proxy seats (`<seats_dir>/<seat>/notary/notary.jsonl` or rotated segments).
///
/// Fails closed on corrupt/unreadable `config.yaml`, symlinked or non-regular seat/notary directories/logs/segments,
/// and ambiguous proxy-vs-non-proxy dual configurations.
pub fn resolve_seat_log(seats_dir: &Path, seat: &str) -> Result<Option<SeatLog>, SeatLogError> {
    if !valid_seat_name(seat) {
        return Ok(None);
    }
    let seat_dir = seats_dir.join(seat);
    match fs::symlink_metadata(&seat_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(SeatLogError::NotaryLog("seat directory is not a real directory".into()));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SeatLogError::NotaryLog(io_error_type(&e))),
    }
    let cfg = parse_proxy_notary_config(&seat_dir)
        .map_err(|e| SeatLogError::ProxyConfig(io_error_type(&e)))?;
    if cfg.enabled {
        if let Some(proxy_log) = cfg.log {
            let proxy_path = PathBuf::from(&proxy_log);
            let default_log = seat_dir.join(NOTARY_SUBDIR).join(NOTARY_LOG_FILE);
            if !same_regular_file(&proxy_path, &default_log) && inspect_non_proxy_log(&seat_dir)?.is_some() {
                return Err(SeatLogError::NotaryLog(
                    "ambiguous notary log: proxy config names a different log while seat notary/notary.jsonl also exists".into(),
                ));
            }
            return Ok(Some(SeatLog::Proxy(proxy_path)));
        }
        if inspect_non_proxy_log(&seat_dir)?.is_some() {
            return Err(SeatLogError::NotaryLog(
                "ambiguous notary log: proxy config enables notary without naming a log while seat notary log exists".into(),
            ));
        }
        return Ok(None);
    }
    Ok(inspect_non_proxy_log(&seat_dir)?.map(SeatLog::NonProxy))
}

#[derive(Clone, Debug, PartialEq)]
struct Tip {
    log_id: String,
    last_seq: i64,
    last_fp: String,
    last_head_seq: i64,
    last_head_at: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

#[derive(Clone, Debug)]
struct CachedTip {
    tick: u64,
    stamp: FileStamp,
    tail_sha256: [u8; 32],
    pk_hex: String,
    tip: Tip,
}

crate::heap_size!(Tip; log_id, last_fp);
crate::heap_size!(CachedTip; pk_hex, tip);

#[derive(Default)]
struct TipCache {
    tick: u64,
    entries: HashMap<PathBuf, CachedTip>,
}

impl TipCache {
    fn get_if_matching(&self, path: &Path, stamp: FileStamp, pk_hex: &str) -> Option<([u8; 32], Tip)> {
        let entry = self.entries.get(path)?;
        if entry.stamp != stamp || entry.pk_hex != pk_hex {
            return None;
        }
        Some((entry.tail_sha256, entry.tip.clone()))
    }

    fn touch(&mut self, path: &Path) {
        if let Some(entry) = self.entries.get_mut(path) {
            self.tick = self.tick.wrapping_add(1);
            entry.tick = self.tick;
        }
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, tail_sha256: [u8; 32], pk_hex: String, tip: Tip) {
        if !self.entries.contains_key(&path) && self.entries.len() >= TIP_CACHE_CAP {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(
            path,
            CachedTip {
                tick,
                stamp,
                tail_sha256,
                pk_hex,
                tip,
            },
        );
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }
}

static TIP_CACHE: OnceLock<Mutex<TipCache>> = OnceLock::new();

fn tip_cache() -> &'static Mutex<TipCache> {
    TIP_CACHE.get_or_init(|| {
        crate::heap::register(|| Some(vec![tip_cache_census()]));
        Mutex::new(TipCache::default())
    })
}

/// Heap-census reading for `notary_chain.rs:TIP_CACHE` (reported via `crate::heap::registered`).
fn tip_cache_census() -> crate::heap::Reading {
    use crate::heap::Reading;
    let r = Reading::new(
        "infra.notary_chain.tip_cache",
        "notary_chain.rs:TIP_CACHE",
        "bounded LRU cache of warm notary.jsonl chain tips",
    )
    .bound(TIP_CACHE_CAP);
    let Some(held) = TIP_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| r.of(c.entries.len(), &c.entries))
}

fn tip_cache_insert(path: PathBuf, stamp: FileStamp, tail_sha256: [u8; 32], pk_hex: String, tip: Tip) {
    let mut cache = tip_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.insert(path, stamp, tail_sha256, pk_hex, tip);
}

fn tip_cache_remove(path: &Path) {
    if let Some(held) = TIP_CACHE.get() {
        let mut cache = held.lock().unwrap_or_else(|p| p.into_inner());
        cache.remove(path);
    }
}

fn read_tail_sha256(file: &mut fs::File, len: u64) -> io::Result<[u8; 32]> {
    let tail_len = usize::try_from(len.min(TAIL_HASH_BYTES as u64)).unwrap_or(TAIL_HASH_BYTES);
    let start = len.saturating_sub(tail_len as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = [0u8; TAIL_HASH_BYTES];
    file.read_exact(&mut buf[..tail_len])?;
    Ok(sha256(&[&buf[..tail_len]]))
}

#[cfg(test)]
thread_local! {
    static SCAN_FILE_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn resolve_tip(path: &Path, expected_pk_hex: &str) -> io::Result<Option<Tip>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            tip_cache_remove(path);
            return Ok(None);
        }
        Err(e) => {
            tip_cache_remove(path);
            return Err(e);
        }
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        tip_cache_remove(path);
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }
    if meta.len() == 0 {
        tip_cache_remove(path);
        return Ok(None);
    }
    let stamp = FileStamp::from_meta(&meta);
    let candidate = {
        let cache = tip_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.get_if_matching(path, stamp, expected_pk_hex)
    };
    if let Some((expected_tail, tip)) = candidate {
        if let Ok(actual_tail) = read_tail_sha256(&mut file, meta.len()) {
            if actual_tail == expected_tail {
                let mut cache = tip_cache().lock().unwrap_or_else(|p| p.into_inner());
                cache.touch(path);
                return Ok(Some(tip));
            }
        }
    }
    drop(file);
    tip_cache_remove(path);
    scan_file(path, expected_pk_hex)
}

fn scan_file(path: &Path, expected_pk_hex: &str) -> io::Result<Option<Tip>> {
    #[cfg(test)]
    SCAN_FILE_CALLS.with(|c| c.set(c.get() + 1));

    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match open_no_follow(path, &mut opts, false) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }
    if meta.len() == 0 {
        return Ok(None);
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut log_id: Option<String> = None;
    let mut last_seq: Option<i64> = None;
    let mut last_fp: Option<String> = None;
    let mut last_head_seq: i64 = -1;
    let mut last_head_at: f64 = 0.0;
    let mut saw_first = false;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_SCAN_LINE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "notary log line exceeds size limit"));
        }
        if !buf.ends_with(b"\n") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "notary log ends with an incomplete line"));
        }
        let line = std::str::from_utf8(&buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "notary log contains non-UTF-8 bytes"))?;
        if line.trim().is_empty() {
            continue;
        }
        let row = pyjson::loads(line)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary log contains malformed JSON"))?;
        let kind = row.get("k").and_then(PyJson::as_str);
        if !saw_first {
            saw_first = true;
            if kind != Some("g") {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "notary log does not open with genesis row"));
            }
            if row.get("pk").and_then(PyJson::as_str) != Some(expected_pk_hex) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "notary log box pk does not match box-key.json"));
            }
            let lid = row
                .get("log")
                .and_then(PyJson::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary genesis row missing log id"))?;
            log_id = Some(lid.to_owned());
        }
        if matches!(kind, Some("g" | "e")) {
            let seq = json_int(row.get("seq"))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary row missing integer seq"))?;
            last_seq = Some(seq);
            last_fp = Some(fingerprint_hex(&row));
        } else if kind == Some("h") && row.get("log").and_then(PyJson::as_str) == log_id.as_deref() {
            if let Some(h_seq) = json_int(row.get("seq")) {
                if h_seq >= last_head_seq {
                    last_head_seq = h_seq;
                    last_head_at = json_num(row.get("t")).unwrap_or(f64::NAN);
                }
            }
        }
    }
    match (log_id, last_seq, last_fp) {
        (Some(log_id), Some(last_seq), Some(last_fp)) => Ok(Some(Tip {
            log_id,
            last_seq,
            last_fp,
            last_head_seq,
            last_head_at,
        })),
        (None, None, None) => Ok(None),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "notary log holds no complete chain tip")),
    }
}

/// Closed rotated segments `<log>.<first>-<last>` in `dir`, oldest first (`notary.py::segments`).
fn closed_segments(log_path: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(dir) = log_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(Vec::new());
    };
    let base = log_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut segs: Vec<(i64, i64, PathBuf)> = Vec::new();
    for item in fs::read_dir(dir)? {
        let name = item?.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(&base).and_then(|r| r.strip_prefix('.')) else {
            continue;
        };
        let mut parts = rest.split('-');
        if let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<i64>(), b.trim().parse::<i64>()) {
                segs.push((a, b, dir.join(name)));
            }
        }
    }
    segs.sort();
    Ok(segs.into_iter().map(|(_, _, p)| p).collect())
}

fn write_row(file: &mut fs::File, row: &PyJson) -> io::Result<()> {
    let mut line = pyjson::dumps_spaced_utf8(row);
    line.push('\n');
    file.write_all(line.as_bytes())
}

fn signed_head_row(key: &NotaryKey, log_id: &str, box_id: &str, seq: i64, fp: &str, at: f64) -> io::Result<PyJson> {
    let unsigned = PyJson::obj([
        ("k", PyJson::str("h")),
        ("log", PyJson::str(log_id)),
        ("box", PyJson::str(box_id)),
        ("seq", PyJson::int(seq)),
        ("fp", PyJson::str(fp)),
        ("t", PyJson::Float(at)),
    ]);
    let msg = pyjson::dumps_canon(&unsigned);
    let sig = slhdsa::sign(&key.param, &key.sk, msg.as_bytes(), HEAD_CTX)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "SLH-DSA head signing failed"))?;
    let mut signed = unsigned;
    signed.set("sig", PyJson::str(&base64_encode(&sig)));
    Ok(signed)
}

fn sanitize_time(at: f64) -> io::Result<f64> {
    if !at.is_finite() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary timestamp is not finite"));
    }
    Ok((at * 1_000_000.0).round() / 1_000_000.0)
}

fn append_signed(
    log_path: &Path,
    box_id: &str,
    key: &NotaryKey,
    body: PyJson,
    at: f64,
    sign_interval_s: f64,
) -> io::Result<i64> {
    let res = append_signed_inner(log_path, box_id, key, body, at, sign_interval_s);
    if res.is_err() {
        tip_cache_remove(log_path);
    }
    res
}

fn should_sign_head(new_seq: i64, prev_head_seq: i64, prev_head_at: f64, at: f64, sign_interval_s: f64) -> bool {
    !sign_interval_s.is_finite()
        || sign_interval_s <= 0.0
        || new_seq == 1
        || prev_head_seq < 0
        || !prev_head_at.is_finite()
        || (at - prev_head_at) >= sign_interval_s
        || at < prev_head_at
}

fn append_signed_inner(
    log_path: &Path,
    box_id: &str,
    key: &NotaryKey,
    body: PyJson,
    at: f64,
    sign_interval_s: f64,
) -> io::Result<i64> {
    let at = sanitize_time(at)?;
    let parent = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "notary log has no parent directory"))?;
    let lock_path = parent.join(".notary.lock");
    let _held = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| io::Error::other(format!("notary lock failed: {e:?}")))?;

    let existing = resolve_tip(log_path, &key.pk_hex)?;
    let mut open_opts = OpenOptions::new();
    open_opts.append(true).read(true).create(true);
    let mut file = open_no_follow(log_path, &mut open_opts, false)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }

    let (log_id, prev_seq, prev_fp, prev_head_seq, prev_head_at) = match existing {
        Some(tip) => (tip.log_id, tip.last_seq, tip.last_fp, tip.last_head_seq, tip.last_head_at),
        None => {
            let segs = closed_segments(log_path)?;
            if let Some(newest) = segs.last() {
                let seg_tip = scan_file(newest, &key.pk_hex)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "newest closed notary segment is empty")
                })?;
                let genesis = PyJson::obj([
                    ("k", PyJson::str("g")),
                    ("seq", PyJson::int(0)),
                    ("log", PyJson::str(&seg_tip.log_id)),
                    ("box", PyJson::str(box_id)),
                    ("param", PyJson::str(&key.param_name)),
                    ("pk", PyJson::str(&key.pk_hex)),
                    ("t", PyJson::Float(at)),
                    ("prev", PyJson::str(&seg_tip.last_fp)),
                ]);
                write_row(&mut file, &genesis)?;
                let g_fp = fingerprint_hex(&genesis);
                (seg_tip.log_id, seg_tip.last_seq, g_fp, -1, 0.0)
            } else {
                let lid = hex_encode(&random_bytes::<8>()?);
                let genesis = PyJson::obj([
                    ("k", PyJson::str("g")),
                    ("seq", PyJson::int(0)),
                    ("log", PyJson::str(&lid)),
                    ("box", PyJson::str(box_id)),
                    ("param", PyJson::str(&key.param_name)),
                    ("pk", PyJson::str(&key.pk_hex)),
                    ("t", PyJson::Float(at)),
                ]);
                write_row(&mut file, &genesis)?;
                let g_fp = fingerprint_hex(&genesis);
                let g_head = signed_head_row(key, &lid, box_id, 0, &g_fp, at)?;
                write_row(&mut file, &g_head)?;
                (lid, 0, g_fp, 0, at)
            }
        }
    };

    let new_seq = prev_seq
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary sequence overflow"))?;
    let entry = PyJson::obj([
        ("k", PyJson::str("e")),
        ("seq", PyJson::int(new_seq)),
        ("t", PyJson::Float(at)),
        ("prev", PyJson::str(&prev_fp)),
        ("body", body),
    ]);
    write_row(&mut file, &entry)?;
    let entry_fp = fingerprint_hex(&entry);
    let (last_head_seq, last_head_at) = if should_sign_head(new_seq, prev_head_seq, prev_head_at, at, sign_interval_s) {
        let head = signed_head_row(key, &log_id, box_id, new_seq, &entry_fp, at)?;
        write_row(&mut file, &head)?;
        (new_seq, at)
    } else {
        (prev_head_seq, prev_head_at)
    };
    file.flush()?;
    file.sync_data()?;

    let meta = file.metadata()?;
    let tail_sha256 = read_tail_sha256(&mut file, meta.len())?;
    let stamp = FileStamp::from_meta(&meta);
    let new_tip = Tip {
        log_id,
        last_seq: new_seq,
        last_fp: entry_fp,
        last_head_seq,
        last_head_at,
    };
    tip_cache_insert(log_path.to_path_buf(), stamp, tail_sha256, key.pk_hex.clone(), new_tip);
    Ok(new_seq)
}

fn load_non_proxy_seat_key(seat_dir: &Path) -> io::Result<Option<NotaryKey>> {
    match fs::symlink_metadata(seat_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, "seat directory is not a real directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    if parse_proxy_notary_config(seat_dir)?.enabled {
        return Ok(None);
    }
    let notary_dir = seat_dir.join(NOTARY_SUBDIR);
    match fs::symlink_metadata(&notary_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary directory is not a real directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    NotaryKey::load(&notary_dir.join(BOX_KEY_FILE))
}

/// Append one signed tool-call entry to `<global_dir>/seats/<seat>/notary/notary.jsonl` when `seat`
/// runs without a proxy notary (`config.yaml` absent or `notary.enabled` not true) and holds a valid
/// `<global_dir>/seats/<seat>/notary/box-key.json`, signing a `k == "h"` head on every entry.
///
/// Returns `Ok(Some(seq))` on append, `Ok(None)` when skipped (proxy owns the log, seat dir absent,
/// or no box key yet), and `Err` on fail-closed integrity/security errors.
pub fn append_for_non_proxy_seat(
    global_dir: &Path,
    seat: &str,
    body: PyJson,
    at: f64,
) -> io::Result<Option<i64>> {
    append_for_non_proxy_seat_with_cadence(global_dir, seat, body, at, 0.0)
}

/// Append one hash-chained tool-call entry to `<global_dir>/seats/<seat>/notary/notary.jsonl` when
/// `seat` runs without a proxy notary and holds a valid `box-key.json`, signing a `k == "h"` head
/// on the `sign_interval_s` cadence (matching `notary.py` `Box.append` / `Box.sign_head`; passing
/// `sign_interval_s <= 0.0` signs every entry immediately).
///
/// Returns `Ok(Some(seq))` on append, `Ok(None)` when skipped (proxy owns the log, seat dir absent,
/// or no box key yet), and `Err` on fail-closed integrity/security errors.
pub fn append_for_non_proxy_seat_with_cadence(
    global_dir: &Path,
    seat: &str,
    body: PyJson,
    at: f64,
    sign_interval_s: f64,
) -> io::Result<Option<i64>> {
    if !valid_seat_name(seat) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seat name"));
    }
    let seat_dir = global_dir.join("seats").join(seat);
    let log_path = seat_dir.join(NOTARY_SUBDIR).join(NOTARY_LOG_FILE);
    let res = append_for_non_proxy_seat_inner(&seat_dir, &log_path, seat, body, at, sign_interval_s);
    if res.is_err() {
        tip_cache_remove(&log_path);
    }
    res
}

fn append_for_non_proxy_seat_inner(
    seat_dir: &Path,
    log_path: &Path,
    seat: &str,
    body: PyJson,
    at: f64,
    sign_interval_s: f64,
) -> io::Result<Option<i64>> {
    let Some(key) = load_non_proxy_seat_key(seat_dir)? else {
        return Ok(None);
    };
    let seq = append_signed(log_path, seat, &key, body, at, sign_interval_s)?;
    Ok(Some(seq))
}

/// Sign and append one `k == "h"` head row covering the current chain tip of
/// `<global_dir>/seats/<seat>/notary/notary.jsonl` when `seat` is a non-proxy seat whose latest
/// hash-chained entry (`tip.last_seq`) is not yet covered by a signed head (`tip.last_head_seq`).
///
/// Returns `Ok(Some(seq))` when a new head was signed and written, `Ok(None)` when skipped (no-op:
/// seat absent, proxy-owned, no key, no log yet, or head already covers the tip), and `Err` on
/// fail-closed integrity/security errors.
pub fn sign_head_for_non_proxy_seat(
    global_dir: &Path,
    seat: &str,
    at: f64,
) -> io::Result<Option<i64>> {
    if !valid_seat_name(seat) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seat name"));
    }
    let seat_dir = global_dir.join("seats").join(seat);
    let log_path = seat_dir.join(NOTARY_SUBDIR).join(NOTARY_LOG_FILE);
    let res = sign_head_for_non_proxy_seat_inner(&seat_dir, &log_path, seat, at);
    if res.is_err() {
        tip_cache_remove(&log_path);
    }
    res
}

fn sign_head_for_non_proxy_seat_inner(
    seat_dir: &Path,
    log_path: &Path,
    seat: &str,
    at: f64,
) -> io::Result<Option<i64>> {
    let at = sanitize_time(at)?;
    let Some(key) = load_non_proxy_seat_key(seat_dir)? else {
        return Ok(None);
    };
    let parent = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "notary log has no parent directory"))?;
    let lock_path = parent.join(".notary.lock");
    let _held = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| io::Error::other(format!("notary lock failed: {e:?}")))?;

    let Some(tip) = resolve_tip(log_path, &key.pk_hex)? else {
        return Ok(None);
    };
    if tip.last_head_seq >= tip.last_seq {
        return Ok(None);
    }
    let mut open_opts = OpenOptions::new();
    open_opts.append(true).read(true);
    let mut file = open_no_follow(log_path, &mut open_opts, false)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }
    let head = signed_head_row(&key, &tip.log_id, seat, tip.last_seq, &tip.last_fp, at)?;
    write_row(&mut file, &head)?;
    file.flush()?;
    file.sync_data()?;

    let meta = file.metadata()?;
    let tail_sha256 = read_tail_sha256(&mut file, meta.len())?;
    let stamp = FileStamp::from_meta(&meta);
    let signed_seq = tip.last_seq;
    let new_tip = Tip {
        log_id: tip.log_id,
        last_seq: signed_seq,
        last_fp: tip.last_fp,
        last_head_seq: signed_seq,
        last_head_at: at,
    };
    tip_cache_insert(log_path.to_path_buf(), stamp, tail_sha256, key.pk_hex.clone(), new_tip);
    Ok(Some(signed_seq))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::base64_decode;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn tmp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-notary-chain-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_test_128f_key(dir: &Path) -> Vec<u8> {
        // Deterministic synthetic SLH-DSA-SHAKE-128f keypair (matches slhdsa::tests vector).
        let pk_root = hex_decode_lower("074649a8847ecb828b67601ab36a9b00").unwrap();
        let sk_seed: Vec<u8> = (1u8..=16).collect();
        let sk_prf: Vec<u8> = (101u8..=116).collect();
        let pk_seed: Vec<u8> = (201u8..=216).collect();
        let mut pk = Vec::with_capacity(32);
        pk.extend_from_slice(&pk_seed);
        pk.extend_from_slice(&pk_root);
        let mut sk = Vec::with_capacity(64);
        sk.extend_from_slice(&sk_seed);
        sk.extend_from_slice(&sk_prf);
        sk.extend_from_slice(&pk);
        fs::create_dir_all(dir).unwrap();
        let doc = serde_json::json!({
            "param": "128f",
            "sk": hex_encode(&sk),
            "pk": hex_encode(&pk),
        });
        fs::write(dir.join("box-key.json"), doc.to_string()).unwrap();
        pk
    }

    #[test]
    fn append_creates_valid_signed_chain_and_detects_key_mismatch_and_corrupt_config() {
        let root = tmp_root("basic");
        let seat_dir = root.join("seats/codex-native");
        let notary_dir = seat_dir.join("notary");
        let pk = write_test_128f_key(&notary_dir);

        let body1 = PyJson::obj([
            ("tool", PyJson::str("Read")),
            ("call", PyJson::str("c1")),
            ("input", PyJson::str(r#"{"file_path":"/repo/README.md"}"#)),
        ]);
        let seq1 = append_for_non_proxy_seat(&root, "codex-native", body1, 1764800100.25)
            .unwrap()
            .expect("must append seq 1");
        assert_eq!(seq1, 1);

        let body2 = PyJson::obj([
            ("result_of", PyJson::str("c1")),
            ("excerpt", PyJson::str("ok")),
            ("is_error", PyJson::Bool(false)),
        ]);
        let seq2 = append_for_non_proxy_seat(&root, "codex-native", body2, 1764800101.5)
            .unwrap()
            .expect("must append seq 2");
        assert_eq!(seq2, 2);

        // Verify genesis, chain links, and every head signature directly with slhdsa::verify.
        let text = fs::read_to_string(notary_dir.join("notary.jsonl")).unwrap();
        let rows: Vec<PyJson> = text.lines().map(|l| pyjson::loads(l).unwrap()).collect();
        assert_eq!(rows.len(), 6, "g + h(0) + e(1) + h(1) + e(2) + h(2)");
        assert_eq!(rows[0].get("k").and_then(PyJson::as_str), Some("g"));
        assert_eq!(rows[2].get("prev").and_then(PyJson::as_str), Some(fingerprint_hex(&rows[0]).as_str()));
        assert_eq!(rows[4].get("prev").and_then(PyJson::as_str), Some(fingerprint_hex(&rows[2]).as_str()));

        let param = slhdsa::param("128f").unwrap();
        for idx in [1usize, 3, 5] {
            let h = &rows[idx];
            assert_eq!(h.get("k").and_then(PyJson::as_str), Some("h"));
            let unsigned = PyJson::obj([
                ("k", h.get("k").unwrap().clone()),
                ("log", h.get("log").unwrap().clone()),
                ("box", h.get("box").unwrap().clone()),
                ("seq", h.get("seq").unwrap().clone()),
                ("fp", h.get("fp").unwrap().clone()),
                ("t", h.get("t").unwrap().clone()),
            ]);
            let msg = pyjson::dumps_canon(&unsigned);
            let sig = base64_decode(h.get("sig").and_then(PyJson::as_str).unwrap()).unwrap();
            assert!(slhdsa::verify(&param, &pk, msg.as_bytes(), &sig, HEAD_CTX));
        }

        // Corrupt non-UTF-8 config.yaml must fail closed with Err rather than appending.
        fs::write(seat_dir.join("config.yaml"), [0xffu8, 0xfe, 0x00]).unwrap();
        let err = append_for_non_proxy_seat(&root, "codex-native", PyJson::obj([("tool", PyJson::str("Read"))]), 1764800102.0)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        fs::remove_file(seat_dir.join("config.yaml")).unwrap();

        // Proxy notary enabled in config.yaml must skip cleanly with Ok(None).
        fs::write(seat_dir.join("config.yaml"), "notary:\n  enabled: true\n  log: \"/tmp/p.jsonl\"\n").unwrap();
        assert_eq!(
            append_for_non_proxy_seat(&root, "codex-native", PyJson::obj([("tool", PyJson::str("Read"))]), 1764800103.0)
                .unwrap(),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refuses_path_traversal_corrupt_key_and_key_mismatch() {
        let root = tmp_root("failclosed");
        assert!(append_for_non_proxy_seat(&root, "../escape", PyJson::obj([]), 1.0).is_err());

        let notary_dir = root.join("seats/bad-key/notary");
        fs::create_dir_all(&notary_dir).unwrap();
        fs::write(notary_dir.join("box-key.json"), "{not-json").unwrap();
        assert!(append_for_non_proxy_seat(&root, "bad-key", PyJson::obj([]), 1.0).is_err());
        assert!(!notary_dir.join("notary.jsonl").exists());

        // Foreign genesis pk in existing log must fail closed.
        let mismatch_dir = root.join("seats/mismatch/notary");
        let _pk = write_test_128f_key(&mismatch_dir);
        fs::write(
            mismatch_dir.join("notary.jsonl"),
            serde_json::json!({"k":"g","seq":0,"log":"abcd1234abcd1234","box":"mismatch","param":"128f","pk":"00".repeat(32),"t":1.0}).to_string() + "\n",
        )
        .unwrap();
        assert!(append_for_non_proxy_seat(&root, "mismatch", PyJson::obj([]), 2.0).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    fn proc_thread_rchar() -> u64 {
        let text = fs::read_to_string("/proc/thread-self/io").expect("/proc/thread-self/io must be readable");
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse::<u64>().ok()))
            .expect("rchar line in /proc/thread-self/io")
    }

    fn scan_calls() -> u64 {
        SCAN_FILE_CALLS.with(std::cell::Cell::get)
    }

    fn verify_chain_links(log_path: &Path, expected_entries: i64) {
        let text = fs::read_to_string(log_path).unwrap();
        let rows: Vec<PyJson> = text.lines().map(|l| pyjson::loads(l).unwrap()).collect();
        assert_eq!(rows[0].get("k").and_then(PyJson::as_str), Some("g"));
        let mut prev_fp = fingerprint_hex(&rows[0]);
        let mut seen = 0i64;
        for row in &rows[1..] {
            if row.get("k").and_then(PyJson::as_str) == Some("e") {
                seen += 1;
                assert_eq!(json_int(row.get("seq")), Some(seen));
                assert_eq!(row.get("prev").and_then(PyJson::as_str), Some(prev_fp.as_str()));
                prev_fp = fingerprint_hex(row);
            }
        }
        assert_eq!(seen, expected_entries);
    }

    #[test]
    fn warm_appends_stay_o1_instead_of_rescanning_full_log() {
        let root = tmp_root("warm-o1");
        let seat_dir = root.join("seats/warm-seat");
        let notary_dir = seat_dir.join("notary");
        let log_path = notary_dir.join("notary.jsonl");
        let _pk = write_test_128f_key(&notary_dir);

        let scans_start = scan_calls();
        // Seed 5 entries first, then measure 30 warm appends (35 total, ~800 KiB log).
        for i in 1..=5i64 {
            let body = PyJson::obj([
                ("tool", PyJson::str("Bash")),
                ("call", PyJson::str(&format!("seed-{i}"))),
                ("input", PyJson::str(r#"{"command":"git status"}"#)),
            ]);
            let seq = append_for_non_proxy_seat(&root, "warm-seat", body, 1764800200.0 + i as f64)
                .unwrap()
                .expect("seed append");
            assert_eq!(seq, i);
        }

        #[cfg(target_os = "linux")]
        let r0 = proc_thread_rchar();

        for i in 6..=35i64 {
            let body = PyJson::obj([
                ("tool", PyJson::str("Read")),
                ("call", PyJson::str(&format!("warm-{i}"))),
                ("input", PyJson::str(r#"{"file_path":"/repo/src/lib.rs"}"#)),
            ]);
            let seq = append_for_non_proxy_seat(&root, "warm-seat", body, 1764800200.0 + i as f64)
                .unwrap()
                .expect("warm append");
            assert_eq!(seq, i);
        }

        assert_eq!(
            scan_calls() - scans_start,
            0,
            "fresh log appends must warm the tip cache with 0 full scan_file calls"
        );

        #[cfg(target_os = "linux")]
        {
            let warm_rchar = proc_thread_rchar().saturating_sub(r0);
            let file_len = fs::metadata(&log_path).unwrap().len();
            eprintln!("NOTARY_CHAIN_O1_METRICS file_bytes={file_len} warm_appends=30 warm_rchar={warm_rchar}B");
            assert!(file_len >= 700_000, "35 signed 128f entries must exceed 700 KiB: {file_len}");
            assert!(
                warm_rchar < 450_000,
                "30 warm appends over a {file_len}-byte log must stay O(1) (<450 KiB rchar), got {warm_rchar} bytes"
            );
        }

        // Cold pre-existing log (simulate daemon restart by evicting cache entry): exactly 1 scan_file
        // on the first append, then 0 scans on subsequent warm appends.
        tip_cache_remove(&log_path);
        let cold_scans_start = scan_calls();
        for i in 36..=40i64 {
            let body = PyJson::obj([
                ("tool", PyJson::str("Read")),
                ("call", PyJson::str(&format!("post-cold-{i}"))),
            ]);
            let seq = append_for_non_proxy_seat(&root, "warm-seat", body, 1764800200.0 + i as f64)
                .unwrap()
                .expect("post-cold append");
            assert_eq!(seq, i);
        }
        assert_eq!(
            scan_calls() - cold_scans_start,
            1,
            "cold pre-existing log must scan once on the first append and hit cache thereafter"
        );

        verify_chain_links(&log_path, 40);

        let reg = crate::heap::registered();
        let entry = reg
            .iter()
            .find(|r| r.owner == "infra.notary_chain.tip_cache")
            .expect("infra.notary_chain.tip_cache must be registered in crate::heap::registered()");
        assert_eq!(entry.bound, Some(TIP_CACHE_CAP));
        assert!(entry.bytes.is_some(), "tip_cache census must report heap bytes");

        tip_cache_remove(&log_path);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tail_tamper_with_preserved_mtime_or_identical_stat_invalidates_and_fails_closed() {
        // Part A: real filesystem same-length in-place tail tamper with mtime preserved.
        let root = tmp_root("tamper");
        let notary_dir = root.join("seats/tamper-a/notary");
        let log_path = notary_dir.join("notary.jsonl");
        let _pk = write_test_128f_key(&notary_dir);

        for i in 1..=2i64 {
            append_for_non_proxy_seat(&root, "tamper-a", PyJson::obj([("tool", PyJson::str("Read"))]), 100.0 + i as f64)
                .unwrap()
                .unwrap();
        }
        let orig_meta = fs::metadata(&log_path).unwrap();
        let orig_mtime = orig_meta.modified().unwrap();
        let mut bytes = fs::read(&log_path).unwrap();
        let len = bytes.len();
        assert!(len > 16);
        // Overwrite the final 8 bytes (preserving length and trailing '\n') with invalid JSON bytes.
        bytes[len - 9..len - 1].copy_from_slice(b"{{BAD!}}");
        {
            let mut f = OpenOptions::new().write(true).open(&log_path).unwrap();
            f.write_all(&bytes).unwrap();
            f.sync_data().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        assert_eq!(fs::metadata(&log_path).unwrap().len(), len as u64);

        let before = scan_calls();
        let err = append_for_non_proxy_seat(&root, "tamper-a", PyJson::obj([("tool", PyJson::str("Read"))]), 103.0)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(scan_calls() - before, 1, "tampered tail must invalidate cache and fall back to scan_file");

        // Part B: force identical FileStamp (dev, ino, len, mtime, mtime_nsec, ctime, ctime_nsec) after
        // same-length tail tamper to prove tail_sha256 itself catches same-tick in-place tampering.
        let notary_dir_b = root.join("seats/tamper-b/notary");
        let log_path_b = notary_dir_b.join("notary.jsonl");
        let _pk_b = write_test_128f_key(&notary_dir_b);
        for i in 1..=2i64 {
            append_for_non_proxy_seat(&root, "tamper-b", PyJson::obj([("tool", PyJson::str("Read"))]), 200.0 + i as f64)
                .unwrap()
                .unwrap();
        }
        let mut bytes_b = fs::read(&log_path_b).unwrap();
        let len_b = bytes_b.len();
        bytes_b[len_b - 9..len_b - 1].copy_from_slice(b"{{BAD!}}");
        fs::write(&log_path_b, &bytes_b).unwrap();
        let post_tamper_stamp = FileStamp::from_meta(&fs::metadata(&log_path_b).unwrap());
        {
            let mut cache = tip_cache().lock().unwrap_or_else(|p| p.into_inner());
            cache
                .entries
                .get_mut(&log_path_b)
                .expect("tamper-b must be in TIP_CACHE")
                .stamp = post_tamper_stamp;
        }
        let before_b = scan_calls();
        let err_b = append_for_non_proxy_seat(&root, "tamper-b", PyJson::obj([("tool", PyJson::str("Read"))]), 203.0)
            .unwrap_err();
        assert_eq!(err_b.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            scan_calls() - before_b,
            1,
            "identical FileStamp with altered tail bytes must miss on tail_sha256 and fall back to scan_file"
        );
        assert!(
            !tip_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entries
                .contains_key(&log_path_b),
            "error in append_for_non_proxy_seat must evict cached tip"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn external_append_truncation_unlink_recreate_and_key_swap_invalidate_cache() {
        let root = tmp_root("invalidation");
        let notary_dir = root.join("seats/inv-seat/notary");
        let log_path = notary_dir.join("notary.jsonl");
        let _pk = write_test_128f_key(&notary_dir);

        // Warm cache with seq 1.
        assert_eq!(
            append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("Read"))]), 300.0)
                .unwrap(),
            Some(1)
        );

        // 1. External valid append (bypassing TIP_CACHE): must miss, scan once, chain seq 3, then warm-hit seq 4.
        let key = NotaryKey::load(&notary_dir.join("box-key.json")).unwrap().unwrap();
        let cur_tip = scan_file(&log_path, &key.pk_hex).unwrap().unwrap();
        let ext_entry = PyJson::obj([
            ("k", PyJson::str("e")),
            ("seq", PyJson::int(cur_tip.last_seq + 1)),
            ("t", PyJson::Float(301.0)),
            ("prev", PyJson::str(&cur_tip.last_fp)),
            ("body", PyJson::obj([("tool", PyJson::str("External"))])),
        ]);
        let ext_fp = fingerprint_hex(&ext_entry);
        let ext_head = signed_head_row(&key, &cur_tip.log_id, "inv-seat", cur_tip.last_seq + 1, &ext_fp, 301.0)
            .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            write_row(&mut f, &ext_entry).unwrap();
            write_row(&mut f, &ext_head).unwrap();
            f.sync_data().unwrap();
        }
        let s0 = scan_calls();
        assert_eq!(
            append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("Read"))]), 302.0)
                .unwrap(),
            Some(3)
        );
        assert_eq!(scan_calls() - s0, 1, "external append must invalidate cache and scan once");
        let s1 = scan_calls();
        assert_eq!(
            append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("Read"))]), 303.0)
                .unwrap(),
            Some(4)
        );
        assert_eq!(scan_calls() - s1, 0, "append after rescan must warm-hit cache");
        verify_chain_links(&log_path, 4);

        // 2. Mid-line truncation: must miss and fail closed via scan_file.
        let full_bytes = fs::read(&log_path).unwrap();
        fs::write(&log_path, &full_bytes[..full_bytes.len() - 5]).unwrap();
        let s2 = scan_calls();
        let err = append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("Read"))]), 304.0)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(scan_calls() - s2, 1, "mid-line truncation must fall back to scan_file");

        // 3. Truncation to 0 bytes: must clear cache and start a fresh chain at seq 1.
        fs::write(&log_path, b"").unwrap();
        assert_eq!(
            append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("Fresh"))]), 305.0)
                .unwrap(),
            Some(1)
        );
        verify_chain_links(&log_path, 1);

        // 4. Unlink + recreate with a fresh inode holding only a valid genesis row: must miss and chain seq 1.
        let recreated_genesis = PyJson::obj([
            ("k", PyJson::str("g")),
            ("seq", PyJson::int(0)),
            ("log", PyJson::str("feedface12345678")),
            ("box", PyJson::str("inv-seat")),
            ("param", PyJson::str(&key.param_name)),
            ("pk", PyJson::str(&key.pk_hex)),
            ("t", PyJson::Float(306.0)),
        ]);
        fs::remove_file(&log_path).unwrap();
        fs::write(&log_path, format!("{}\n", pyjson::dumps_spaced_utf8(&recreated_genesis))).unwrap();
        let s3 = scan_calls();
        assert_eq!(
            append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("AfterRecreate"))]), 307.0)
                .unwrap(),
            Some(1)
        );
        assert_eq!(scan_calls() - s3, 1, "unlink+recreate must invalidate cache and scan new inode");
        verify_chain_links(&log_path, 1);

        // 5. Swap box-key.json to a different valid 128f keypair: pk_hex mismatch must invalidate cache and fail closed.
        let other_pk = [0xabu8; 32];
        let mut other_sk = [0x11u8; 64];
        other_sk[32..].copy_from_slice(&other_pk);
        let other_doc = serde_json::json!({
            "param": "128f",
            "sk": hex_encode(&other_sk),
            "pk": hex_encode(&other_pk),
        });
        fs::write(notary_dir.join("box-key.json"), other_doc.to_string()).unwrap();
        let s4 = scan_calls();
        let err = append_for_non_proxy_seat(&root, "inv-seat", PyJson::obj([("tool", PyJson::str("WrongKey"))]), 308.0)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(scan_calls() - s4, 1, "box-key.json swap must invalidate cache and fail closed via scan_file");

        tip_cache_remove(&log_path);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tip_cache_enforces_lru_bound() {
        let mut cache = TipCache::default();
        let stamp = FileStamp {
            dev: 1,
            ino: 1,
            len: 100,
            mtime: 10,
            mtime_nsec: 0,
            ctime: 10,
            ctime_nsec: 0,
        };
        let tip = Tip {
            log_id: "log1".into(),
            last_seq: 1,
            last_fp: "aa".repeat(32),
            last_head_seq: 1,
            last_head_at: 100.0,
        };
        for i in 0..TIP_CACHE_CAP {
            cache.insert(PathBuf::from(format!("/seat-{i}/notary.jsonl")), stamp, [0u8; 32], "pk".into(), tip.clone());
        }
        assert_eq!(cache.entries.len(), TIP_CACHE_CAP);
        // Touch seat-0 so seat-1 becomes the least recently used entry.
        cache.touch(Path::new("/seat-0/notary.jsonl"));
        cache.insert(
            PathBuf::from(format!("/seat-{TIP_CACHE_CAP}/notary.jsonl")),
            stamp,
            [0u8; 32],
            "pk".into(),
            tip,
        );
        assert_eq!(cache.entries.len(), TIP_CACHE_CAP);
        assert!(cache.entries.contains_key(Path::new("/seat-0/notary.jsonl")));
        assert!(!cache.entries.contains_key(Path::new("/seat-1/notary.jsonl")));
        assert!(cache.entries.contains_key(Path::new(&format!("/seat-{TIP_CACHE_CAP}/notary.jsonl"))));
    }

    #[test]
    fn cadence_appends_skip_intermediate_heads_and_sign_head_on_demand_covers_tip() {
        let root = tmp_root("cadence");
        let notary_dir = root.join("seats/cadence-seat/notary");
        let log_path = notary_dir.join("notary.jsonl");
        let pk = write_test_128f_key(&notary_dir);
        let param = slhdsa::param("128f").unwrap();

        let count_heads = |p: &Path| -> Vec<i64> {
            fs::read_to_string(p)
                .unwrap()
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| pyjson::loads(l).unwrap())
                .filter(|r| r.get("k").and_then(PyJson::as_str) == Some("h"))
                .map(|r| json_int(r.get("seq")).unwrap())
                .collect()
        };

        // 1. 20 appends within 30s at sign_interval_s = 60.0 write ONLY h(0) + h(1) (2 heads total).
        let scans_start = scan_calls();
        for i in 1..=20i64 {
            let body = PyJson::obj([
                ("tool", PyJson::str("Read")),
                ("call", PyJson::str(&format!("cad-{i}"))),
            ]);
            let at = 1_764_900_000.0 + (i as f64) * 1.5; // 1.5s..30.0s -> span 28.5s < 60s
            let seq = append_for_non_proxy_seat_with_cadence(&root, "cadence-seat", body, at, 60.0)
                .unwrap()
                .expect("cadence append");
            assert_eq!(seq, i);
        }
        assert_eq!(scan_calls() - scans_start, 0, "warm cadence appends must stay O(1)");
        assert_eq!(
            count_heads(&log_path),
            vec![0, 1],
            "20 appends within 30s at 60s cadence must write only h(0) + h(1)"
        );
        verify_chain_links(&log_path, 20);

        // 2. sign_head_for_non_proxy_seat signs h(20) on demand; second call is a zero-write no-op.
        let h20_at = 1_764_900_035.0;
        assert_eq!(
            sign_head_for_non_proxy_seat(&root, "cadence-seat", h20_at).unwrap(),
            Some(20)
        );
        assert_eq!(count_heads(&log_path), vec![0, 1, 20]);
        let len_after_h20 = fs::metadata(&log_path).unwrap().len();
        assert_eq!(
            sign_head_for_non_proxy_seat(&root, "cadence-seat", h20_at + 1.0).unwrap(),
            None,
            "second sign_head with no new entries must be a no-op"
        );
        assert_eq!(fs::metadata(&log_path).unwrap().len(), len_after_h20);

        // 3. Append 21 at +5s after h(20) skips head; append 22 at +61s after h(20) writes h(22).
        assert_eq!(
            append_for_non_proxy_seat_with_cadence(
                &root,
                "cadence-seat",
                PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str("cad-21"))]),
                h20_at + 5.0,
                60.0,
            )
            .unwrap(),
            Some(21)
        );
        assert_eq!(count_heads(&log_path), vec![0, 1, 20]);
        assert_eq!(
            append_for_non_proxy_seat_with_cadence(
                &root,
                "cadence-seat",
                PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str("cad-22"))]),
                h20_at + 61.0,
                60.0,
            )
            .unwrap(),
            Some(22)
        );
        assert_eq!(count_heads(&log_path), vec![0, 1, 20, 22]);

        // 4. Cold cache recovery (daemon restart): scan_file restores last_head_seq=22 & last_head_at,
        // so entry 23 at +10s still skips signing, and a backwards clock at -5s signs conservatively.
        tip_cache_remove(&log_path);
        let cold_scans = scan_calls();
        assert_eq!(
            append_for_non_proxy_seat_with_cadence(
                &root,
                "cadence-seat",
                PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str("cad-23"))]),
                h20_at + 71.0,
                60.0,
            )
            .unwrap(),
            Some(23)
        );
        assert_eq!(scan_calls() - cold_scans, 1, "cold recovery scans once");
        assert_eq!(count_heads(&log_path), vec![0, 1, 20, 22]);

        assert_eq!(
            append_for_non_proxy_seat_with_cadence(
                &root,
                "cadence-seat",
                PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str("cad-24-backwards"))]),
                h20_at + 50.0, // earlier than last_head_at (h20_at + 61.0)
                60.0,
            )
            .unwrap(),
            Some(24)
        );
        assert_eq!(count_heads(&log_path), vec![0, 1, 20, 22, 24]);

        // 5. Verify every head signature cryptographically with slhdsa::verify.
        verify_chain_links(&log_path, 24);
        let text = fs::read_to_string(&log_path).unwrap();
        for line in text.lines() {
            let row = pyjson::loads(line).unwrap();
            if row.get("k").and_then(PyJson::as_str) == Some("h") {
                let unsigned = PyJson::obj([
                    ("k", row.get("k").unwrap().clone()),
                    ("log", row.get("log").unwrap().clone()),
                    ("box", row.get("box").unwrap().clone()),
                    ("seq", row.get("seq").unwrap().clone()),
                    ("fp", row.get("fp").unwrap().clone()),
                    ("t", row.get("t").unwrap().clone()),
                ]);
                let msg = pyjson::dumps_canon(&unsigned);
                let sig = base64_decode(row.get("sig").and_then(PyJson::as_str).unwrap()).unwrap();
                assert!(slhdsa::verify(&param, &pk, msg.as_bytes(), &sig, HEAD_CTX));
            }
        }

        // 6. sign_interval_s = 0.0 rollback preserves per-entry signing.
        let rb_dir = root.join("seats/rollback-seat/notary");
        let rb_log = rb_dir.join("notary.jsonl");
        let _rb_pk = write_test_128f_key(&rb_dir);
        for i in 1..=3i64 {
            assert_eq!(
                append_for_non_proxy_seat_with_cadence(
                    &root,
                    "rollback-seat",
                    PyJson::obj([("tool", PyJson::str("Read"))]),
                    1_764_900_500.0 + i as f64,
                    0.0,
                )
                .unwrap(),
                Some(i)
            );
        }
        assert_eq!(count_heads(&rb_log), vec![0, 1, 2, 3]);

        tip_cache_remove(&log_path);
        tip_cache_remove(&rb_log);
        let _ = fs::remove_dir_all(&root);
    }
}
