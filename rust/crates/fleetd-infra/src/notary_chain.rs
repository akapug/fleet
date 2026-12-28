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
const SCAN_BUF_BYTES: usize = 256 << 10;
const TIP_CACHE_CAP: usize = 64;
const TAIL_HASH_BYTES: usize = 4096;
/// Default open `notary.jsonl` rotation threshold (64 MiB), well below `fleetd-front`'s 128 MiB
/// half-budget (half of `notary.prefix_hash_bytes` = 256 MiB) for append-only growth verification.
pub const DEFAULT_ROTATE_BYTES: u64 = 64 << 20;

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
    first_entry_seq: Option<i64>,
    last_seq: i64,
    last_fp: String,
    can_sign_tip: bool,
    last_head_seq: i64,
    last_head_at: f64,
}

/// The canonical file stamp, reused here rather than a private twin.
use crate::filecache::FileStamp;

/// Left as its own shape on purpose: it is the canonical `FileStamp` projected without dev/ino
/// (those are the append-ring key), built via `from_stamp`, not a second stat reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StampPoint {
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl StampPoint {
    fn from_stamp(s: FileStamp) -> Self {
        Self {
            len: s.len,
            mtime: s.mtime,
            mtime_nsec: s.mtime_nsec,
            ctime: s.ctime,
            ctime_nsec: s.ctime_nsec,
        }
    }

/// own-stamp: StampPoint projects the canonical stamp without dev and ino
    fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

const APPEND_RECENT_CAP: usize = 16;

/// Writer-backed proof of an unbroken sequence of pure in-process `O_APPEND` writes (and an
/// optional closing `rename_in_dir_noreplace`) on one inode `(dev, ino)` under `.notary.lock`.
///
/// Any external modification advances `ctime`/`mtime` or changes `len`, breaking `pre == last` on
/// the next write (bumping `gen` and resetting `base` + `recent`) and failing `contains(new)`
/// immediately on reads before the next write. Fixed-size inline ring: zero dynamic allocations.
#[derive(Clone, Debug)]
struct AppendChain {
    tick: u64,
    gen: u64,
    base: StampPoint,
    last: StampPoint,
    recent: [StampPoint; APPEND_RECENT_CAP],
    recent_len: usize,
    recent_head: usize,
}

impl AppendChain {
    fn new(tick: u64, gen: u64, base: StampPoint, last: StampPoint) -> Self {
        let mut recent = [base; APPEND_RECENT_CAP];
        let recent_len = if last == base {
            1
        } else {
            recent[1] = last;
            2
        };
        Self {
            tick,
            gen,
            base,
            last,
            recent,
            recent_len,
            recent_head: 0,
        }
    }

    fn contains(&self, pt: StampPoint) -> bool {
        pt == self.last || pt == self.base || self.recent[..self.recent_len].contains(&pt)
    }

    fn push_recent(&mut self, pt: StampPoint) {
        if self.recent_len < APPEND_RECENT_CAP {
            self.recent[self.recent_len] = pt;
            self.recent_len += 1;
        } else {
            self.recent[self.recent_head] = pt;
            self.recent_head = (self.recent_head + 1) % APPEND_RECENT_CAP;
        }
    }
}

impl crate::heap::HeapSize for AppendChain {
    fn heap_bytes(&self) -> usize {
        0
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
    next_append_gen: u64,
    append_proofs: HashMap<(u64, u64), AppendChain>,
}

impl TipCache {
    fn get_for_pk(&self, path: &Path, pk_hex: &str) -> Option<(FileStamp, [u8; 32], Tip)> {
        let entry = self.entries.get(path)?;
        if entry.pk_hex != pk_hex {
            return None;
        }
        Some((entry.stamp, entry.tail_sha256, entry.tip.clone()))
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

    fn record_append(&mut self, pre: FileStamp, post: FileStamp) {
        let key = (pre.dev, pre.ino);
        let pre_pt = StampPoint::from_stamp(pre);
        let post_pt = StampPoint::from_stamp(post);
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(chain) = self.append_proofs.get_mut(&key) {
            if chain.last == pre_pt {
                chain.tick = tick;
                chain.last = post_pt;
                chain.push_recent(post_pt);
                return;
            }
        }
        if !self.append_proofs.contains_key(&key) && self.append_proofs.len() >= TIP_CACHE_CAP {
            if let Some(oldest) = self
                .append_proofs
                .iter()
                .min_by_key(|(_, c)| c.tick)
                .map(|(k, _)| *k)
            {
                self.append_proofs.remove(&oldest);
            }
        }
        self.next_append_gen = self.next_append_gen.wrapping_add(1).max(1);
        let gen = self.next_append_gen;
        self.append_proofs
            .insert(key, AppendChain::new(tick, gen, pre_pt, post_pt));
    }

    fn invalidate_inode(&mut self, dev: u64, ino: u64) {
        self.append_proofs.remove(&(dev, ino));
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
    use crate::heap::{HeapSize, Reading};
    let r = Reading::new(
        "infra.notary_chain.tip_cache",
        "notary_chain.rs:TIP_CACHE",
        "bounded LRU cache of warm notary.jsonl chain tips",
    )
    .bound(TIP_CACHE_CAP);
    let Some(held) = TIP_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| {
        r.entries(c.entries.len())
            .bytes(c.entries.heap_bytes().saturating_add(c.append_proofs.heap_bytes()) as u64)
    })
}

fn append_proof_record(pre: FileStamp, post: FileStamp) {
    let mut cache = tip_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.record_append(pre, post);
}

fn append_proof_invalidate(dev: u64, ino: u64) {
    if let Some(held) = TIP_CACHE.get() {
        let mut cache = held.lock().unwrap_or_else(|p| p.into_inner());
        cache.invalidate_inode(dev, ino);
    }
}

/// Return the active in-process append-chain generation if `meta` matches a stamp produced by this
/// process's unbroken append-only `notary_chain` writer on `(dev, ino)`.
pub fn current_append_gen(meta: &fs::Metadata) -> Option<u64> {
    let held = TIP_CACHE.get()?;
    let pt = StampPoint::from_meta(meta);
    let cache = held.lock().unwrap_or_else(|p| p.into_inner());
    let chain = cache.append_proofs.get(&(meta.dev(), meta.ino()))?;
    chain.contains(pt).then_some(chain.gen)
}

/// Prove that the transition from `old_meta` (optionally stamped with `old_gen`) to `new_meta` on
/// the same inode consisted exclusively of unbroken in-process `O_APPEND` writes (and an optional
/// closing rename) performed by `notary_chain` with zero intervening external modifications.
///
/// Returns `Some(gen)` only when proven; any external write, tamper, truncation, or inode change
/// fails closed with `None` so the caller falls back to full SHA-256 prefix verification.
pub fn prove_append_only(
    old_meta: &fs::Metadata,
    old_gen: Option<u64>,
    new_meta: &fs::Metadata,
) -> Option<u64> {
    if (old_meta.dev(), old_meta.ino()) != (new_meta.dev(), new_meta.ino())
        || new_meta.len() < old_meta.len()
    {
        return None;
    }
    let held = TIP_CACHE.get()?;
    let old_pt = StampPoint::from_meta(old_meta);
    let new_pt = StampPoint::from_meta(new_meta);
    let cache = held.lock().unwrap_or_else(|p| p.into_inner());
    let chain = cache.append_proofs.get(&(new_meta.dev(), new_meta.ino()))?;
    if !chain.contains(new_pt) {
        return None;
    }
    if old_gen == Some(chain.gen) || chain.contains(old_pt) {
        Some(chain.gen)
    } else {
        None
    }
}

/// Write `batch` to an `O_APPEND` notary log under `.notary.lock`, sync it, and record the exact
/// `pre -> post` metadata transition into the in-process writer append proof when the resulting
/// length matches `pre.len + batch.len()`. Fails closed (invalidating the inode proof) on any
/// I/O error or unexpected concurrent length delta.
fn write_batch_and_record_append(file: &mut fs::File, batch: &[u8]) -> io::Result<fs::Metadata> {
    let pre_meta = file.metadata()?;
    if !pre_meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }
    let pre = FileStamp::from_meta(&pre_meta);
    if let Err(err) = file
        .write_all(batch)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_data())
    {
        append_proof_invalidate(pre.dev, pre.ino);
        return Err(err);
    }
    let post_meta = file.metadata()?;
    let post = FileStamp::from_meta(&post_meta);
    if !batch.is_empty()
        && (pre.dev, pre.ino) == (post.dev, post.ino)
        && Some(post.len) == pre.len.checked_add(batch.len() as u64)
    {
        append_proof_record(pre, post);
    } else {
        append_proof_invalidate(pre.dev, pre.ino);
        if (post.dev, post.ino) != (pre.dev, pre.ino) {
            append_proof_invalidate(post.dev, post.ino);
        }
    }
    Ok(post_meta)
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

/// Read the next non-blank JSON object row from a buffered `notary.jsonl` reader, failing closed
/// on oversized lines, incomplete trailing lines, non-UTF-8 bytes, or malformed JSON.
fn read_next_notary_row<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<Option<PyJson>> {
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', buf)?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_SCAN_LINE_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "notary log line exceeds size limit"));
        }
        if !buf.ends_with(b"\n") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "notary log ends with an incomplete line"));
        }
        let line = std::str::from_utf8(buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "notary log contains non-UTF-8 bytes"))?;
        if line.trim().is_empty() {
            continue;
        }
        let row = pyjson::loads(line)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary log contains malformed JSON"))?;
        return Ok(Some(row));
    }
}

fn scan_tail_from(file: &mut fs::File, offset: u64, mut tip: Tip) -> io::Result<Tip> {
    #[cfg(test)]
    SCAN_FILE_CALLS.with(|c| c.set(c.get() + 1));

    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::with_capacity(SCAN_BUF_BYTES, file);
    let mut buf = Vec::new();
    while let Some(row) = read_next_notary_row(&mut reader, &mut buf)? {
        match row.get("k").and_then(PyJson::as_str) {
            Some("g") => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected genesis row in appended notary tail",
                ));
            }
            Some("e") => {
                let seq = json_int(row.get("seq"))
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary row missing integer seq"))?;
                let expected_seq = tip
                    .last_seq
                    .checked_add(1)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary sequence overflow"))?;
                if seq != expected_seq {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "notary log entry sequence does not follow previous tip",
                    ));
                }
                if row.get("prev").and_then(PyJson::as_str) != Some(tip.last_fp.as_str()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "notary log entry prev hash does not match previous tip",
                    ));
                }
                if tip.first_entry_seq.is_none() {
                    tip.first_entry_seq = Some(seq);
                }
                tip.last_seq = seq;
                tip.last_fp = fingerprint_hex(&row);
                tip.can_sign_tip = true;
            }
            Some("h") if row.get("log").and_then(PyJson::as_str) == Some(tip.log_id.as_str()) => {
                if let Some(h_seq) = json_int(row.get("seq")) {
                    if h_seq >= tip.last_head_seq {
                        tip.last_head_seq = h_seq;
                        tip.last_head_at = json_num(row.get("t")).unwrap_or(f64::NAN);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(tip)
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
        cache.get_for_pk(path, expected_pk_hex)
    };
    if let Some((cached_stamp, expected_tail, cached_tip)) = candidate {
        if cached_stamp == stamp {
            if let Ok(actual_tail) = read_tail_sha256(&mut file, meta.len()) {
                if actual_tail == expected_tail {
                    let mut cache = tip_cache().lock().unwrap_or_else(|p| p.into_inner());
                    cache.touch(path);
                    return Ok(Some(cached_tip));
                }
            }
        } else if cached_stamp.dev == stamp.dev
            && cached_stamp.ino == stamp.ino
            && cached_stamp.len > 0
            && stamp.len > cached_stamp.len
        {
            if let Ok(prefix_tail) = read_tail_sha256(&mut file, cached_stamp.len) {
                if prefix_tail == expected_tail {
                    let new_tip = match scan_tail_from(&mut file, cached_stamp.len, cached_tip) {
                        Ok(t) => t,
                        Err(e) => {
                            tip_cache_remove(path);
                            return Err(e);
                        }
                    };
                    let new_tail = read_tail_sha256(&mut file, stamp.len)?;
                    tip_cache_insert(
                        path.to_path_buf(),
                        stamp,
                        new_tail,
                        expected_pk_hex.to_owned(),
                        new_tip.clone(),
                    );
                    return Ok(Some(new_tip));
                }
            }
        }
    }
    drop(file);
    tip_cache_remove(path);
    match scan_file_with_meta(path, expected_pk_hex)? {
        Some((scan_stamp, scan_tail, tip)) => {
            tip_cache_insert(
                path.to_path_buf(),
                scan_stamp,
                scan_tail,
                expected_pk_hex.to_owned(),
                tip.clone(),
            );
            Ok(Some(tip))
        }
        None => Ok(None),
    }
}

fn scan_file(path: &Path, expected_pk_hex: &str) -> io::Result<Option<Tip>> {
    scan_file_with_meta(path, expected_pk_hex).map(|opt| opt.map(|(_, _, tip)| tip))
}

fn scan_file_with_meta(path: &Path, expected_pk_hex: &str) -> io::Result<Option<(FileStamp, [u8; 32], Tip)>> {
    #[cfg(test)]
    SCAN_FILE_CALLS.with(|c| c.set(c.get() + 1));

    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, false) {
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
    let stamp = FileStamp::from_meta(&meta);
    let mut reader = BufReader::with_capacity(SCAN_BUF_BYTES, &mut file);
    let mut buf = Vec::new();
    let mut log_id: Option<String> = None;
    let mut genesis_prev: Option<String> = None;
    let mut first_entry_seq: Option<i64> = None;
    let mut last_seq: Option<i64> = None;
    let mut last_fp: Option<String> = None;
    let mut last_head_seq: i64 = -1;
    let mut last_head_at: f64 = 0.0;
    let mut saw_first = false;
    while let Some(row) = read_next_notary_row(&mut reader, &mut buf)? {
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
            genesis_prev = row
                .get("prev")
                .and_then(PyJson::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if matches!(kind, Some("g" | "e")) {
            let seq = json_int(row.get("seq"))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "notary row missing integer seq"))?;
            if kind == Some("e") && first_entry_seq.is_none() {
                first_entry_seq = Some(seq);
            }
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
    drop(reader);
    let tail_sha256 = read_tail_sha256(&mut file, meta.len())?;
    match (log_id, last_seq, last_fp) {
        (Some(log_id), Some(last_seq), Some(last_fp)) => {
            if let Some(prev_hex) = genesis_prev {
                if first_entry_seq.is_none() {
                    let segs = closed_segments(path)?;
                    let newest = segs.last().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "continuation notary genesis has no entries or preceding closed segment",
                        )
                    })?;
                    let seg_tip = scan_file(newest, expected_pk_hex)?.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "newest closed notary segment is empty")
                    })?;
                    if seg_tip.log_id != log_id || seg_tip.last_fp != prev_hex {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "continuation notary genesis does not match newest closed segment",
                        ));
                    }
                    return Ok(Some((
                        stamp,
                        tail_sha256,
                        Tip {
                            log_id,
                            first_entry_seq: None,
                            last_seq: seg_tip.last_seq,
                            last_fp,
                            can_sign_tip: false,
                            last_head_seq: -1,
                            last_head_at: 0.0,
                        },
                    )));
                }
            }
            Ok(Some((
                stamp,
                tail_sha256,
                Tip {
                    log_id,
                    first_entry_seq,
                    last_seq,
                    last_fp,
                    can_sign_tip: true,
                    last_head_seq,
                    last_head_at,
                },
            )))
        }
        (None, None, None) => Ok(None),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "notary log holds no complete chain tip")),
    }
}

/// Closed rotated segments `<log>.<first>-<last>` in `dir` with their parsed `(first, last, path)`,
/// oldest first (`notary.py::segments`).
pub fn closed_segments_with_ranges(log_path: &Path) -> io::Result<Vec<(i64, i64, PathBuf)>> {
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
    Ok(segs)
}

/// Closed rotated segments `<log>.<first>-<last>` in `dir`, oldest first (`notary.py::segments`).
fn closed_segments(log_path: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(closed_segments_with_ranges(log_path)?.into_iter().map(|(_, _, p)| p).collect())
}

fn append_row_bytes(buf: &mut Vec<u8>, row: &PyJson) {
    let line = pyjson::dumps_spaced_utf8(row);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
}

#[cfg(test)]
fn write_row(file: &mut fs::File, row: &PyJson) -> io::Result<()> {
    let mut buf = Vec::new();
    append_row_bytes(&mut buf, row);
    file.write_all(&buf)
}

fn continuation_genesis_row(
    log_id: &str,
    box_id: &str,
    key: &NotaryKey,
    prev_fp: &str,
    at: f64,
) -> PyJson {
    PyJson::obj([
        ("k", PyJson::str("g")),
        ("seq", PyJson::int(0)),
        ("log", PyJson::str(log_id)),
        ("box", PyJson::str(box_id)),
        ("param", PyJson::str(&key.param_name)),
        ("pk", PyJson::str(&key.pk_hex)),
        ("t", PyJson::Float(at)),
        ("prev", PyJson::str(prev_fp)),
    ])
}

/// Close and atomically rename the open `notary.jsonl` to `<log>.<first>-<last>` under the held
/// notary lock, ensuring its tip has a signed head, refusing symlinks and existing segment targets,
/// clearing `TIP_CACHE`, and returning a newly created `O_CREAT | O_EXCL | O_NOFOLLOW` open log.
#[allow(clippy::too_many_arguments)]
fn rotate_open_log(
    parent: &Path,
    log_path: &Path,
    box_id: &str,
    key: &NotaryKey,
    mut file: fs::File,
    open_meta: &fs::Metadata,
    tip: &Tip,
    at: f64,
) -> io::Result<fs::File> {
    let Some(first_seq) = tip.first_entry_seq else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "cannot rotate notary log without entries"));
    };
    if first_seq < 1 || tip.last_seq < first_seq {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid notary segment sequence range"));
    }
    let base = log_path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "notary log has no file name"))?;
    let base_str = base
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "notary log name is not UTF-8"))?;
    let seg_name = format!("{base_str}.{first_seq}-{}", tip.last_seq);
    match fs::symlink_metadata(parent.join(&seg_name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("notary segment already exists: {seg_name}"),
            ));
        }
        Err(e) => return Err(e),
    }

    if tip.last_head_seq < tip.last_seq {
        let close_head = signed_head_row(key, &tip.log_id, box_id, tip.last_seq, &tip.last_fp, at)?;
        let mut close_buf = Vec::new();
        append_row_bytes(&mut close_buf, &close_head);
        let _ = write_batch_and_record_append(&mut file, &close_buf)?;
    }
    drop(file);

    let path_meta = fs::symlink_metadata(log_path)?;
    if !path_meta.file_type().is_file()
        || (path_meta.dev(), path_meta.ino()) != (open_meta.dev(), open_meta.ino())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "notary log changed or became a symlink before rotation",
        ));
    }
    let pre_rename = FileStamp::from_meta(&path_meta);

    crate::fs::rename_in_dir_noreplace(parent, base, std::ffi::OsStr::new(&seg_name))?;
    if let Ok(post_rename_meta) = fs::symlink_metadata(parent.join(&seg_name)) {
        let post_rename = FileStamp::from_meta(&post_rename_meta);
        if post_rename_meta.file_type().is_file()
            && (post_rename.dev, post_rename.ino) == (pre_rename.dev, pre_rename.ino)
            && post_rename.len == pre_rename.len
            && (post_rename.mtime, post_rename.mtime_nsec) == (pre_rename.mtime, pre_rename.mtime_nsec)
        {
            append_proof_record(pre_rename, post_rename);
        } else {
            append_proof_invalidate(pre_rename.dev, pre_rename.ino);
        }
    } else {
        append_proof_invalidate(pre_rename.dev, pre_rename.ino);
    }
    tip_cache_remove(log_path);

    let mut create_opts = OpenOptions::new();
    create_opts.append(true).read(true).create_new(true);
    let new_file = open_no_follow(log_path, &mut create_opts, false)?;
    if !new_file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "rotated notary log is not a regular file"));
    }
    Ok(new_file)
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
    max_open_bytes: u64,
) -> io::Result<i64> {
    let res = append_signed_inner(log_path, box_id, key, body, at, sign_interval_s, max_open_bytes);
    if res.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::WouldBlock) {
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
    max_open_bytes: u64,
) -> io::Result<i64> {
    let at = sanitize_time(at)?;
    let parent = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "notary log has no parent directory"))?;
    let lock_path = parent.join(".notary.lock");
    let _held = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| io::Error::new(io::ErrorKind::WouldBlock, format!("notary lock failed: {e:?}")))?;

    let existing = resolve_tip(log_path, &key.pk_hex)?;
    let mut open_opts = OpenOptions::new();
    open_opts.append(true).read(true).create(true);
    let mut file = open_no_follow(log_path, &mut open_opts, false)?;
    let open_meta = file.metadata()?;
    if !open_meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }

    let mut created_new_file = false;
    let mut batch = Vec::new();
    let (log_id, first_entry_seq, prev_seq, prev_fp, prev_head_seq, prev_head_at) = match existing {
        Some(tip) if max_open_bytes > 0 && open_meta.len() >= max_open_bytes && tip.first_entry_seq.is_some() => {
            file = rotate_open_log(parent, log_path, box_id, key, file, &open_meta, &tip, at)?;
            created_new_file = true;
            let genesis = continuation_genesis_row(&tip.log_id, box_id, key, &tip.last_fp, at);
            append_row_bytes(&mut batch, &genesis);
            let g_fp = fingerprint_hex(&genesis);
            (tip.log_id, None, tip.last_seq, g_fp, -1, 0.0)
        }
        Some(tip) => (
            tip.log_id,
            tip.first_entry_seq,
            tip.last_seq,
            tip.last_fp,
            tip.last_head_seq,
            tip.last_head_at,
        ),
        None => {
            created_new_file = open_meta.len() == 0;
            let segs = closed_segments(log_path)?;
            if let Some(newest) = segs.last() {
                let seg_tip = scan_file(newest, &key.pk_hex)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "newest closed notary segment is empty")
                })?;
                let genesis = continuation_genesis_row(&seg_tip.log_id, box_id, key, &seg_tip.last_fp, at);
                append_row_bytes(&mut batch, &genesis);
                let g_fp = fingerprint_hex(&genesis);
                (seg_tip.log_id, None, seg_tip.last_seq, g_fp, -1, 0.0)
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
                append_row_bytes(&mut batch, &genesis);
                let g_fp = fingerprint_hex(&genesis);
                let g_head = signed_head_row(key, &lid, box_id, 0, &g_fp, at)?;
                append_row_bytes(&mut batch, &g_head);
                (lid, None, 0, g_fp, 0, at)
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
    append_row_bytes(&mut batch, &entry);
    let entry_fp = fingerprint_hex(&entry);
    let (last_head_seq, last_head_at) = if should_sign_head(new_seq, prev_head_seq, prev_head_at, at, sign_interval_s) {
        let head = signed_head_row(key, &log_id, box_id, new_seq, &entry_fp, at)?;
        append_row_bytes(&mut batch, &head);
        (new_seq, at)
    } else {
        (prev_head_seq, prev_head_at)
    };
    let meta = write_batch_and_record_append(&mut file, &batch)?;
    if created_new_file {
        crate::fs::sync_dir(parent)?;
    }

    let tail_sha256 = read_tail_sha256(&mut file, meta.len())?;
    let stamp = FileStamp::from_meta(&meta);
    let new_tip = Tip {
        log_id,
        first_entry_seq: Some(first_entry_seq.unwrap_or(new_seq)),
        last_seq: new_seq,
        last_fp: entry_fp,
        can_sign_tip: true,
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
    append_for_non_proxy_seat_with_cadence_and_rotate(
        global_dir,
        seat,
        body,
        at,
        sign_interval_s,
        DEFAULT_ROTATE_BYTES,
    )
}

/// Append one hash-chained tool-call entry to `<global_dir>/seats/<seat>/notary/notary.jsonl`,
/// signing heads on the `sign_interval_s` cadence and rotating the open log into
/// `<log>.<first>-<last>` once it reaches `max_open_bytes` (`0` disables rotation).
pub fn append_for_non_proxy_seat_with_cadence_and_rotate(
    global_dir: &Path,
    seat: &str,
    body: PyJson,
    at: f64,
    sign_interval_s: f64,
    max_open_bytes: u64,
) -> io::Result<Option<i64>> {
    if !valid_seat_name(seat) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid seat name"));
    }
    let seat_dir = global_dir.join("seats").join(seat);
    let log_path = seat_dir.join(NOTARY_SUBDIR).join(NOTARY_LOG_FILE);
    let res = append_for_non_proxy_seat_inner(&seat_dir, &log_path, seat, body, at, sign_interval_s, max_open_bytes);
    if res.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::WouldBlock) {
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
    max_open_bytes: u64,
) -> io::Result<Option<i64>> {
    let Some(key) = load_non_proxy_seat_key(seat_dir)? else {
        return Ok(None);
    };
    let seq = append_signed(log_path, seat, &key, body, at, sign_interval_s, max_open_bytes)?;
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
    if res.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::WouldBlock) {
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
        .map_err(|e| io::Error::new(io::ErrorKind::WouldBlock, format!("notary lock failed: {e:?}")))?;

    let Some(tip) = resolve_tip(log_path, &key.pk_hex)? else {
        return Ok(None);
    };
    if !tip.can_sign_tip || tip.last_head_seq >= tip.last_seq {
        return Ok(None);
    }
    let mut open_opts = OpenOptions::new();
    open_opts.append(true).read(true);
    let mut file = open_no_follow(log_path, &mut open_opts, false)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "notary log is not a regular file"));
    }
    let head = signed_head_row(&key, &tip.log_id, seat, tip.last_seq, &tip.last_fp, at)?;
    let mut head_buf = Vec::new();
    append_row_bytes(&mut head_buf, &head);
    let meta = write_batch_and_record_append(&mut file, &head_buf)?;
    let tail_sha256 = read_tail_sha256(&mut file, meta.len())?;
    let stamp = FileStamp::from_meta(&meta);
    let signed_seq = tip.last_seq;
    let new_tip = Tip {
        log_id: tip.log_id,
        first_entry_seq: tip.first_entry_seq,
        last_seq: signed_seq,
        last_fp: tip.last_fp,
        can_sign_tip: true,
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

    fn verify_head_sig(param: &Param, pk: &[u8], row: &PyJson) {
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
        assert!(slhdsa::verify(param, pk, msg.as_bytes(), &sig, HEAD_CTX));
    }

    fn parse_seg_range(seg: &Path) -> (i64, i64) {
        let name = seg.file_name().unwrap().to_string_lossy();
        let range = name.strip_prefix("notary.jsonl.").expect("segment suffix");
        let (a, b) = range.split_once('-').unwrap();
        (a.parse().unwrap(), b.parse().unwrap())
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
            verify_head_sig(&param, &pk, h);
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
                verify_head_sig(&param, &pk, &row);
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

    #[test]
    fn warm_tip_cache_stays_valid_across_rotation_and_cold_recovery() {
        let root = tmp_root("rotate-cache");
        let seat = "rot-cache-seat";
        let notary_dir = root.join("seats").join(seat).join("notary");
        let log_path = notary_dir.join("notary.jsonl");
        let pk = write_test_128f_key(&notary_dir);
        let param = slhdsa::param("128f").unwrap();

        // Threshold just above initial g+h(0)+e(1)+h(1) (~46 KiB for 128f) so a handful of
        // cadence-skipped ~2 KiB entries push the open log past the threshold.
        let rotate_bytes: u64 = 52 * 1024;
        let payload = "p".repeat(2048);

        let scans_before = scan_calls();
        let mut seq = 0i64;
        let mut first_rot_seg: Option<PathBuf> = None;
        for i in 1..=25i64 {
            let body = PyJson::obj([
                ("tool", PyJson::str("Bash")),
                ("call", PyJson::str(&format!("rot-{i}"))),
                ("input", PyJson::str(&payload)),
            ]);
            let got = append_for_non_proxy_seat_with_cadence_and_rotate(
                &root,
                seat,
                body,
                1_765_000_000.0 + (i as f64) * 1.0,
                60.0,
                rotate_bytes,
            )
            .unwrap()
            .expect("append");
            seq += 1;
            assert_eq!(got, seq, "sequence must advance strictly across rotation");
            let segs = closed_segments(&log_path).unwrap();
            if first_rot_seg.is_none() && !segs.is_empty() {
                first_rot_seg = Some(segs[0].clone());
                // Append 3 more warm entries into the fresh open log right after rotation.
                for extra in 1..=3i64 {
                    let next_i = i + extra;
                    let extra_body = PyJson::obj([
                        ("tool", PyJson::str("Read")),
                        ("call", PyJson::str(&format!("post-rot-{extra}"))),
                    ]);
                    let next_got = append_for_non_proxy_seat_with_cadence_and_rotate(
                        &root,
                        seat,
                        extra_body,
                        1_765_000_000.0 + (next_i as f64) * 1.0,
                        60.0,
                        rotate_bytes,
                    )
                    .unwrap()
                    .expect("post-rotation warm append");
                    seq += 1;
                    assert_eq!(next_got, seq);
                }
                break;
            }
        }
        let seg1 = first_rot_seg.expect("appending past rotate_bytes must cut a closed segment");
        assert_eq!(
            scan_calls() - scans_before,
            0,
            "warm TIP_CACHE must stay valid before, during, and after rotation with 0 rescans"
        );

        // Closing segment must end with a valid signed head covering its last entry.
        let (seg1_first, seg1_last) = parse_seg_range(&seg1);
        assert_eq!(seg1_first, 1);
        assert!(seg1_last >= 2 && seg1_last < seq);
        let seg1_rows: Vec<PyJson> = fs::read_to_string(&seg1)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| pyjson::loads(l).unwrap())
            .collect();
        let last_head = seg1_rows.last().expect("closing segment last row");
        assert_eq!(last_head.get("k").and_then(PyJson::as_str), Some("h"));
        assert_eq!(json_int(last_head.get("seq")), Some(seg1_last));
        verify_head_sig(&param, &pk, last_head);

        // Evict TIP_CACHE (simulating a cold process) and append into the rotated open log:
        // must scan once, keep exact seq & first_entry_seq, then warm-hit and cut a second
        // segment named `<seg1_last+1>-<seg2_last>`.
        tip_cache_remove(&log_path);
        let cold_scans = scan_calls();
        seq += 1;
        let cold_got = append_for_non_proxy_seat_with_cadence_and_rotate(
            &root,
            seat,
            PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str("cold-after-rot"))]),
            1_765_000_050.0,
            60.0,
            rotate_bytes,
        )
        .unwrap()
        .expect("cold append after rotation");
        assert_eq!(cold_got, seq);
        assert_eq!(scan_calls() - cold_scans, 1, "cold recovery after rotation scans open log once");

        let warm_after_cold = scan_calls();
        let mut second_rot_seg: Option<PathBuf> = None;
        for j in 1..=30i64 {
            seq += 1;
            let got = append_for_non_proxy_seat_with_cadence_and_rotate(
                &root,
                seat,
                PyJson::obj([
                    ("tool", PyJson::str("Bash")),
                    ("call", PyJson::str(&format!("rot2-{j}"))),
                    ("input", PyJson::str(&payload)),
                ]),
                1_765_000_050.0 + (j as f64) * 0.5,
                60.0,
                rotate_bytes,
            )
            .unwrap()
            .expect("second segment append");
            assert_eq!(got, seq);
            let segs = closed_segments(&log_path).unwrap();
            if segs.len() >= 2 {
                second_rot_seg = Some(segs[1].clone());
                break;
            }
        }
        assert_eq!(
            scan_calls() - warm_after_cold,
            0,
            "subsequent appends and second rotation must warm-hit TIP_CACHE with 0 rescans"
        );
        let seg2 = second_rot_seg.expect("second rotation must cut second segment");
        let (seg2_first, seg2_last) = parse_seg_range(&seg2);
        assert_eq!(
            seg2_first,
            seg1_last + 1,
            "second segment must start at seg1_last + 1 (preserving first_entry_seq across cold recovery)"
        );
        assert!(seg2_last >= seg2_first && seg2_last < seq);

        // Verify continuous hash chain across seg1 -> seg2 -> open notary.jsonl.
        let mut all_files = closed_segments(&log_path).unwrap();
        all_files.push(log_path.clone());
        let mut prev_fp: Option<String> = None;
        let mut expect_seq = 1i64;
        for f in &all_files {
            for line in fs::read_to_string(f).unwrap().lines().filter(|l| !l.trim().is_empty()) {
                let row = pyjson::loads(line).unwrap();
                match row.get("k").and_then(PyJson::as_str) {
                    Some("g") => {
                        if let Some(prev) = &prev_fp {
                            assert_eq!(row.get("prev").and_then(PyJson::as_str), Some(prev.as_str()));
                        }
                        prev_fp = Some(fingerprint_hex(&row));
                    }
                    Some("e") => {
                        assert_eq!(json_int(row.get("seq")), Some(expect_seq));
                        assert_eq!(row.get("prev").and_then(PyJson::as_str), prev_fp.as_deref());
                        prev_fp = Some(fingerprint_hex(&row));
                        expect_seq += 1;
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(expect_seq - 1, seq);

        // Fail-closed: if the target segment path already exists, rotation must refuse overwrite
        // with AlreadyExists and leave both the existing segment and open log intact.
        let colliding_name = format!("notary.jsonl.{}-{seq}", seg2_last + 1);
        let colliding_path = notary_dir.join(&colliding_name);
        fs::write(&colliding_path, b"sentinel-existing-segment\n").unwrap();
        let err = append_for_non_proxy_seat_with_cadence_and_rotate(
            &root,
            seat,
            PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str("collide"))]),
            1_765_000_200.0,
            60.0,
            1, // force immediate rotation attempt
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&colliding_path).unwrap(), b"sentinel-existing-segment\n");

        tip_cache_remove(&log_path);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        fs::read_to_string("/proc/thread-self/io")
            .expect("/proc/thread-self/io")
            .lines()
            .find_map(|line| line.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse().ok())
            .expect("rchar")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn external_append_noop_sign_head_and_lock_timeout_avoid_full_log_rescan_rchar() {
        let root = tmp_root("rchar-incremental");
        let notary_dir = root.join("seats/rchar-seat/notary");
        let log_path = notary_dir.join("notary.jsonl");
        let _pk = write_test_128f_key(&notary_dir);

        // Build a ~4.2 MiB valid hash-chained open log (rotation disabled for setup).
        let pad = "p".repeat(20 * 1024);
        let mut at = 1_765_000_000.0;
        for i in 1..=205i64 {
            at += 0.1;
            let body = PyJson::obj([
                ("tool", PyJson::str("Read")),
                ("call", PyJson::str(&format!("big-{i}"))),
                ("input", PyJson::str(&pad)),
            ]);
            assert_eq!(
                append_for_non_proxy_seat_with_cadence_and_rotate(&root, "rchar-seat", body, at, 60.0, 0).unwrap(),
                Some(i)
            );
        }
        at += 1.0;
        assert_eq!(sign_head_for_non_proxy_seat(&root, "rchar-seat", at).unwrap(), Some(205));
        let log_len = fs::metadata(&log_path).unwrap().len();
        assert!(log_len >= 4 * 1024 * 1024, "seeded notary.jsonl must be >= 4 MiB, got {log_len}");

        // Case A: External valid append (bypassing TIP_CACHE, e.g. out-of-process witness-seat / writer).
        // Next in-process append must incrementally scan only the appended delta (< 128 KiB), NOT all 4+ MiB.
        let key = NotaryKey::load(&notary_dir.join("box-key.json")).unwrap().unwrap();
        let cur_tip = scan_file(&log_path, &key.pk_hex).unwrap().unwrap();
        at += 1.0;
        let ext_entry = PyJson::obj([
            ("k", PyJson::str("e")),
            ("seq", PyJson::int(cur_tip.last_seq + 1)),
            ("t", PyJson::Float(at)),
            ("prev", PyJson::str(&cur_tip.last_fp)),
            ("body", PyJson::obj([("tool", PyJson::str("External"))])),
        ]);
        let ext_fp = fingerprint_hex(&ext_entry);
        let ext_head = signed_head_row(&key, &cur_tip.log_id, "rchar-seat", cur_tip.last_seq + 1, &ext_fp, at)
            .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            write_row(&mut f, &ext_entry).unwrap();
            write_row(&mut f, &ext_head).unwrap();
            f.sync_data().unwrap();
        }
        at += 1.0;
        let r0 = thread_rchar();
        assert_eq!(
            append_for_non_proxy_seat_with_cadence_and_rotate(
                &root,
                "rchar-seat",
                PyJson::obj([("tool", PyJson::str("AfterExt"))]),
                at,
                60.0,
                0,
            )
            .unwrap(),
            Some(207)
        );
        let ext_rchar = thread_rchar().saturating_sub(r0);
        assert!(
            ext_rchar < 128 * 1024,
            "external append over {log_len} B notary.jsonl read {ext_rchar} B (expected < 128 KiB)"
        );

        // Case B: Cold no-op sign_head_for_non_proxy_seat must populate TIP_CACHE so subsequent
        // sign_head and append calls stay O(tail) instead of rescanning 4+ MiB each time.
        at += 1.0;
        assert_eq!(sign_head_for_non_proxy_seat(&root, "rchar-seat", at).unwrap(), Some(207));
        tip_cache_remove(&log_path);
        assert_eq!(sign_head_for_non_proxy_seat(&root, "rchar-seat", at + 1.0).unwrap(), None);
        let r1 = thread_rchar();
        assert_eq!(sign_head_for_non_proxy_seat(&root, "rchar-seat", at + 2.0).unwrap(), None);
        assert_eq!(
            append_for_non_proxy_seat_with_cadence_and_rotate(
                &root,
                "rchar-seat",
                PyJson::obj([("tool", PyJson::str("AfterNoopSign"))]),
                at + 3.0,
                60.0,
                0,
            )
            .unwrap(),
            Some(208)
        );
        let noop_rchar = thread_rchar().saturating_sub(r1);
        assert!(
            noop_rchar < 128 * 1024,
            "calls after cold no-op sign_head over {log_len} B notary.jsonl read {noop_rchar} B (expected < 128 KiB)"
        );

        // Case C: Transient .notary.lock timeout must NOT evict TIP_CACHE.
        let lock_path = notary_dir.join(".notary.lock");
        let held = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(1), LOCK_STEP)
            .expect("hold test notary lock");
        let lock_err = append_for_non_proxy_seat_with_cadence_and_rotate(
            &root,
            "rchar-seat",
            PyJson::obj([("tool", PyJson::str("Contended"))]),
            at + 4.0,
            60.0,
            0,
        )
        .unwrap_err();
        assert!(lock_err.to_string().contains("notary lock failed"), "{lock_err}");
        drop(held);
        let r2 = thread_rchar();
        assert_eq!(
            append_for_non_proxy_seat_with_cadence_and_rotate(
                &root,
                "rchar-seat",
                PyJson::obj([("tool", PyJson::str("AfterLockTimeout"))]),
                at + 5.0,
                60.0,
                0,
            )
            .unwrap(),
            Some(209)
        );
        let after_lock_rchar = thread_rchar().saturating_sub(r2);
        assert!(
            after_lock_rchar < 128 * 1024,
            "append after lock timeout over {log_len} B notary.jsonl read {after_lock_rchar} B (expected < 128 KiB)"
        );

        // Fail-closed check: external append with broken prev link must fail closed with InvalidData.
        let bad_entry = PyJson::obj([
            ("k", PyJson::str("e")),
            ("seq", PyJson::int(210)),
            ("t", PyJson::Float(at + 6.0)),
            ("prev", PyJson::str(&"00".repeat(32))),
            ("body", PyJson::obj([("tool", PyJson::str("TamperedLink"))])),
        ]);
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            write_row(&mut f, &bad_entry).unwrap();
            f.sync_data().unwrap();
        }
        let err = append_for_non_proxy_seat_with_cadence_and_rotate(
            &root,
            "rchar-seat",
            PyJson::obj([("tool", PyJson::str("ShouldFail"))]),
            at + 7.0,
            60.0,
            0,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        tip_cache_remove(&log_path);
        let _ = fs::remove_dir_all(&root);
    }

    // danger: false-green: external 1-byte tamper of an active notary log must break writer append proof so Checker runs full SHA-256 prefix verification
    #[test]
    fn append_proof_tracks_unbroken_appends_and_rotation_and_rejects_external_tamper() {
        let root = tmp_root("append-proof");
        let seat = "proof-seat";
        let notary_dir = root.join("seats").join(seat).join("notary");
        let log_path = notary_dir.join("notary.jsonl");
        let _pk = write_test_128f_key(&notary_dir);
        let at = 1_765_200_000.0;
        let append = |call: &str, t: f64, rot: u64| {
            let body = PyJson::obj([("tool", PyJson::str("Read")), ("call", PyJson::str(call))]);
            append_for_non_proxy_seat_with_cadence_and_rotate(&root, seat, body, t, 60.0, rot).unwrap()
        };

        assert_eq!(append("p1", at, 0), Some(1));
        let m1 = fs::metadata(&log_path).unwrap();
        let g1 = current_append_gen(&m1).expect("first write must stamp append gen");
        for i in 2..=5i64 {
            assert_eq!(append(&format!("p{i}"), at + i as f64, 0), Some(i));
        }
        assert_eq!(sign_head_for_non_proxy_seat(&root, seat, at + 6.0).unwrap(), Some(5));
        let m5 = fs::metadata(&log_path).unwrap();
        assert_eq!(prove_append_only(&m1, Some(g1), &m5), Some(g1));
        assert_eq!(prove_append_only(&m1, None, &m5), Some(g1));

        // External 1-byte pwrite must immediately break proof before AND after a later write.
        let mut f = OpenOptions::new().write(true).open(&log_path).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"{").unwrap();
        f.flush().unwrap();
        drop(f);
        assert_eq!(prove_append_only(&m5, Some(g1), &fs::metadata(&log_path).unwrap()), None);

        assert_eq!(append("p6", at + 7.0, 0), Some(6));
        let m6 = fs::metadata(&log_path).unwrap();
        assert_eq!(prove_append_only(&m5, Some(g1), &m6), None);
        let g2 = current_append_gen(&m6).expect("new gen after external write");
        assert_ne!(g2, g1);

        // Rotation preserves unbroken proof across close_head + rename_in_dir_noreplace.
        assert_eq!(append("p7", at + 8.0, 1), Some(7));
        let seg_meta = fs::metadata(notary_dir.join("notary.jsonl.1-6")).unwrap();
        assert_eq!(prove_append_only(&m6, Some(g2), &seg_meta), Some(g2));

        tip_cache_remove(&log_path);
        let _ = fs::remove_dir_all(&root);
    }
}
