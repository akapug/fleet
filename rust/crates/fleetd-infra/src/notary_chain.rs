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

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::crypto::{base64_encode, hex_decode_lower, hex_encode, random_bytes};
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

struct Tip {
    log_id: String,
    last_seq: i64,
    last_fp: String,
}

fn scan_file(path: &Path, expected_pk_hex: &str) -> io::Result<Option<Tip>> {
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
        }
    }
    match (log_id, last_seq, last_fp) {
        (Some(log_id), Some(last_seq), Some(last_fp)) => Ok(Some(Tip { log_id, last_seq, last_fp })),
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

fn append_signed(log_path: &Path, box_id: &str, key: &NotaryKey, body: PyJson, at: f64) -> io::Result<i64> {
    let at = sanitize_time(at)?;
    let parent = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "notary log has no parent directory"))?;
    let lock_path = parent.join(".notary.lock");
    let _held = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| io::Error::other(format!("notary lock failed: {e:?}")))?;

    let existing = scan_file(log_path, &key.pk_hex)?;
    let mut open_opts = OpenOptions::new();
    open_opts.append(true).create(true);
    let mut file = open_no_follow(log_path, &mut open_opts, false)?;

    let (log_id, prev_seq, prev_fp) = match existing {
        Some(tip) => (tip.log_id, tip.last_seq, tip.last_fp),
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
                (seg_tip.log_id, seg_tip.last_seq, g_fp)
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
                (lid, 0, g_fp)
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
    let head = signed_head_row(key, &log_id, box_id, new_seq, &entry_fp, at)?;
    write_row(&mut file, &head)?;
    file.flush()?;
    Ok(new_seq)
}

/// Append one signed tool-call entry to `<global_dir>/seats/<seat>/notary/notary.jsonl` when `seat`
/// runs without a proxy notary (`config.yaml` absent or `notary.enabled` not true) and holds a valid
/// `<global_dir>/seats/<seat>/notary/box-key.json`.
///
/// Returns `Ok(Some(seq))` on append, `Ok(None)` when skipped (proxy owns the log, seat dir absent,
/// or no box key yet), and `Err` on fail-closed integrity/security errors.
pub fn append_for_non_proxy_seat(
    global_dir: &Path,
    seat: &str,
    body: PyJson,
    at: f64,
) -> io::Result<Option<i64>> {
    if !valid_seat_name(seat) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seat name"));
    }
    let seat_dir = global_dir.join("seats").join(seat);
    match fs::symlink_metadata(&seat_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, "seat directory is not a real directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    if parse_proxy_notary_config(&seat_dir)?.enabled {
        return Ok(None);
    }
    let notary_dir = seat_dir.join(NOTARY_SUBDIR);
    match fs::symlink_metadata(&notary_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary directory is not a real directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let Some(key) = NotaryKey::load(&notary_dir.join(BOX_KEY_FILE))? else {
        return Ok(None);
    };
    let seq = append_signed(&notary_dir.join(NOTARY_LOG_FILE), seat, &key, body, at)?;
    Ok(Some(seq))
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
}
