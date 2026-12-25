//! THE COUNT IS A RATE WITH BOTH PARTS. "13 429s" is unreadable without "of 180 requests in 3 minutes": 13 of 180 is a
//! different fleet from 13 of 13. A verdict here always carries `reached`, `requests` and the window.
//!
//! COST. One streamed pass from a bisected offset (`fleetd_infra::tail::seek_since`), never the whole file: the ledger is
//! gigabytes on the hub.

use fleetd_infra::filecache::FileStamp;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};


pub const LEDGER: &str = "proxy-usage.jsonl";

/// The shape `capacity::Activity` consumes: a seat's `(is it spending, why/what)` over one window.
pub type SeatActivity = BTreeMap<String, (Option<bool>, String)>;

/// A reader over many seats in one pass: `capacity::gone_activity` takes this, so the ledger is read once per round.
pub type ProxyReader = Arc<dyn Fn(&[String], f64) -> SeatActivity + Send + Sync>;

pub const DEFAULT_WINDOW_MIN: i64 = 3;

/// How far back the reader will look for rows before it gives up and says UNKNOWN rather than reading a whole huge file.
const SPAN_MAX_BYTES: u64 = 256 << 20;
const SCAN_CACHE_MAX_FILES: usize = 16;
const SCAN_CACHE_MAX_EVENTS_PER_FILE: usize = 65_536;
const SCAN_CACHE_MAX_BYTES: usize = 8 << 20;
const FILE_LAST_CACHE_MAX: usize = 256;
const PROXY429_PROBE_BYTES: usize = 64;


#[derive(Clone)]
enum CachedRow {
    Request {
        when: f64,
        seat: String,
        is_429: bool,
        is_refusal: bool,
    },
    Read {
        when: f64,
        seat: String,
        ok: bool,
        status: String,
        reason: Option<String>,
    },
}

impl CachedRow {
    fn when(&self) -> f64 {
        match self {
            Self::Request { when, .. } | Self::Read { when, .. } => *when,
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::Request { seat, .. } => 40 + seat.len(),
            Self::Read { seat, status, reason, .. } => {
                64 + seat.len() + status.len() + reason.as_ref().map_or(0, String::len)
            }
        }
    }
}

struct CachedSegment {
    tick: u64,
    stamp: FileStamp,
    cursor: u64,
    tail_probe: Vec<u8>,
    covered_since: f64,
    max_row_ts: Option<f64>,
    base_offset: u64,
    rows: Vec<CachedRow>,
    approx_bytes: usize,
}

#[derive(Default)]
struct ScanWindowCache {
    tick: u64,
    bytes: usize,
    entries: BTreeMap<PathBuf, CachedSegment>,
}

impl ScanWindowCache {
    fn remove(&mut self, path: &Path) {
        if let Some(old) = self.entries.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn insert(&mut self, path: PathBuf, mut seg: CachedSegment) {
        if seg.approx_bytes > SCAN_CACHE_MAX_BYTES / 2 || seg.rows.len() > SCAN_CACHE_MAX_EVENTS_PER_FILE {
            self.remove(&path);
            return;
        }
        self.remove(&path);
        while self.entries.len() >= SCAN_CACHE_MAX_FILES
            || self.bytes.saturating_add(seg.approx_bytes) > SCAN_CACHE_MAX_BYTES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        seg.tick = self.tick;
        self.bytes = self.bytes.saturating_add(seg.approx_bytes);
        self.entries.insert(path, seg);
    }
}

static SCAN_WINDOW_CACHE: OnceLock<Mutex<ScanWindowCache>> = OnceLock::new();

fn scan_window_cache() -> &'static Mutex<ScanWindowCache> {
    SCAN_WINDOW_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "planner.proxy429.scan_window_cache",
                "proxy429.rs:SCAN_WINDOW_CACHE",
                "stat-keyed incremental proxy-usage window segment cache",
            )
            .bound(SCAN_CACHE_MAX_FILES)
            .bound_bytes(SCAN_CACHE_MAX_BYTES as u64);
            let Some(cache) = SCAN_WINDOW_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(cache, |r, c| r.entries(c.entries.len()).bytes(c.bytes as u64))])
        });
        Mutex::new(ScanWindowCache::default())
    })
}

struct CachedFileLast {
    tick: u64,
    stamp: FileStamp,
    tail_probe: Vec<u8>,
    answer: Option<Option<u16>>,
    answer_offset: Option<u64>,
    mtime_s: f64,
}

#[derive(Default)]
struct FileLastCache {
    tick: u64,
    entries: BTreeMap<(PathBuf, u64), CachedFileLast>,
}

impl FileLastCache {
    fn insert(&mut self, key: (PathBuf, u64), mut entry: CachedFileLast) {
        self.entries.remove(&key);
        while self.entries.len() >= FILE_LAST_CACHE_MAX {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(key, entry);
    }
}

static FILE_LAST_CACHE: OnceLock<Mutex<FileLastCache>> = OnceLock::new();

fn file_last_cache() -> &'static Mutex<FileLastCache> {
    FILE_LAST_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "planner.proxy429.file_last_cache",
                "proxy429.rs:FILE_LAST_CACHE",
                "stat-keyed incremental proxy.log FINAL answer cache",
            )
            .bound(FILE_LAST_CACHE_MAX);
            let Some(cache) = FILE_LAST_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(cache, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(FileLastCache::default())
    })
}

struct ScanAppendCandidate {
    stamp: FileStamp,
    cursor: u64,
    probe: Vec<u8>,
    covered_since: f64,
    max_row_ts: Option<f64>,
    base_offset: u64,
    rows: Vec<CachedRow>,
}

struct FileLastAppendCandidate {
    stamp: FileStamp,
    probe: Vec<u8>,
    answer: Option<Option<u16>>,
    answer_offset: Option<u64>,
}

fn evict_scan_segment(path: &Path) {
    if let Ok(mut cache) = scan_window_cache().lock() {
        cache.remove(path);
    }
}

fn evict_file_last(key: &(PathBuf, u64)) {
    if let Ok(mut cache) = file_last_cache().lock() {
        cache.entries.remove(key);
    }
}

fn seg_approx_bytes(path: &Path, probe_len: usize, rows: &[CachedRow]) -> usize {
    path.as_os_str()
        .len()
        .saturating_add(probe_len)
        .saturating_add(128)
        .saturating_add(rows.iter().map(CachedRow::approx_bytes).sum::<usize>())
}

fn parse_usage_line(line: &str) -> Result<Option<CachedRow>, ()> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    let Ok(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
        return Err(());
    };
    let Some(seat) = row["seat"].as_str() else {
        return Ok(None);
    };
    match row["kind"].as_str() {
        Some("request") => {
            let when = row["at"].as_f64().or_else(|| row["ts"].as_f64()).unwrap_or(0.0);
            let fail = row.get("fail").and_then(Value::as_object);
            let is_429 = fail.and_then(|f| f.get("status_code")).and_then(Value::as_f64) == Some(429.0);
            let is_refusal = is_429
                && rate_refusal(fail.and_then(|f| f.get("body")).and_then(Value::as_str).unwrap_or_default());
            Ok(Some(CachedRow::Request { when, seat: seat.to_owned(), is_429, is_refusal }))
        }
        Some("read") => {
            let when = row["ts"].as_f64().or_else(|| row["at"].as_f64()).unwrap_or(0.0);
            let status = row["status"].as_str().unwrap_or("UNKNOWN").to_owned();
            let ok = status == "READ" || row["closed"].as_bool() == Some(true);
            let reason = row["reason"].as_str().filter(|r| !r.is_empty()).map(str::to_owned);
            Ok(Some(CachedRow::Read { when, seat: seat.to_owned(), ok, status, reason }))
        }
        _ => Ok(None),
    }
}

fn apply_cached_row(
    row: &CachedRow,
    since: f64,
    now: f64,
    saw_read_rows: &mut bool,
    seats: &mut BTreeMap<String, SeatCounts>,
) {
    match row {
        CachedRow::Request { when, seat, is_429, is_refusal } => {
            if *when < since || *when > now {
                return;
            }
            let e = seats.entry(seat.clone()).or_default();
            e.requests += 1;
            e.last_at = Some(e.last_at.map_or(*when, |l| l.max(*when)));
            if *is_429 {
                e.reached += 1;
                if *is_refusal {
                    e.refused += 1;
                }
            }
        }
        CachedRow::Read { when, seat, ok, status, reason } => {
            if *when < since || *when > now {
                return;
            }
            *saw_read_rows = true;
            let e = seats.entry(seat.clone()).or_default();
            if e.last_read.as_ref().is_none_or(|(prev, ..)| *when >= *prev) {
                e.last_read = Some((*when, *ok, status.clone(), reason.clone()));
            }
        }
    }
}

#[derive(Default)]
struct SeatCounts {
    requests: i64,
    reached: i64,
    /// The 429s among `reached` that refused the seat's own rate ([`rate_refusal`]).
    refused: i64,
    last_at: Option<f64>,
    /// Newest `kind == "read"` row in the window: `(ts, ok, status, reason)`.
    last_read: Option<(f64, bool, String, Option<String>)>,
}

struct WindowScan {
    window_min: i64,
    window_s: i64,
    unparsed: i64,
    /// True when the window carried at least one `kind == "read"` row (the proxy meter is active).
    saw_read_rows: bool,
    seats: BTreeMap<String, SeatCounts>,
}

/// One streamed pass over `proxy-usage.jsonl` and its UTC daily segments from the bisected window start, shared by
/// `read`, `read_many` and `activity_of`.
fn scan_window(state_root: &Path, now: f64, window_min: i64) -> Result<WindowScan, String> {
    let (window_min, path) = (window_min.max(1), state_root.join(LEDGER));
    let window_s = (window_min as f64) * 60.0;
    let segs = fleetd_infra::ledger_resume::segments(&path)
        .map_err(|e| format!("{} does not read: {e}", path.display()))?;
    if segs.is_empty() {
        return Err(format!("{LEDGER} is not at {}", path.display()));
    }
    let since = now - window_s;
    let floor_day = fleetd_infra::ledger_resume::utc_day(since);
    let now_day = fleetd_infra::ledger_resume::utc_day(now);
    let candidates: Vec<_> = segs
        .iter()
        .filter(|s| s.day.is_none_or(|d| d >= floor_day && d <= now_day))
        .collect();
    let (mut unparsed, mut saw_read_rows, mut seats) = (0i64, false, BTreeMap::<String, SeatCounts>::new());
    let mut total_span = 0u64;
    for seg in candidates {
        let mut append_candidate: Option<ScanAppendCandidate> = None;
        let pre_meta = match std::fs::symlink_metadata(&seg.path) {
            Ok(meta) if meta.file_type().is_file() => {
                let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
                if let Ok(mut cache) = scan_window_cache().lock() {
                    if let Some(entry) = cache.entries.get(&seg.path) {
                        let empty_before_since = entry.rows.is_empty()
                            && entry.max_row_ts.is_some_and(|t| t < since);
                        let covers_window = since >= entry.covered_since || empty_before_since;
                        if settled
                            && entry.stamp == stamp
                            && entry.cursor == stamp.len
                            && covers_window
                        {
                            let span = stamp.len.saturating_sub(entry.base_offset);
                            if total_span.saturating_add(span) <= SPAN_MAX_BYTES {
                                total_span = total_span.saturating_add(span);
                                let rows = entry.rows.clone();
                                cache.tick = cache.tick.wrapping_add(1);
                                let tick = cache.tick;
                                if let Some(entry_mut) = cache.entries.get_mut(&seg.path) {
                                    entry_mut.tick = tick;
                                }
                                drop(cache);
                                for row in &rows {
                                    apply_cached_row(row, since, now, &mut saw_read_rows, &mut seats);
                                }
                                continue;
                            }
                        } else if entry.stamp.dev == stamp.dev
                            && entry.stamp.ino == stamp.ino
                            && (stamp.len > entry.cursor || (stamp.len == entry.cursor && entry.stamp == stamp))
                            && entry.cursor > 0
                            && !entry.tail_probe.is_empty()
                            && entry.cursor >= entry.tail_probe.len() as u64
                            && covers_window
                            && stamp.len.saturating_sub(entry.base_offset) <= SPAN_MAX_BYTES
                        {
                            append_candidate = Some(ScanAppendCandidate {
                                stamp: entry.stamp,
                                cursor: entry.cursor,
                                probe: entry.tail_probe.clone(),
                                covered_since: entry.covered_since,
                                max_row_ts: entry.max_row_ts,
                                base_offset: entry.base_offset,
                                rows: entry.rows.clone(),
                            });
                        }
                    }
                }
                Some(stamp)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                evict_scan_segment(&seg.path);
                continue;
            }
            _ => {
                evict_scan_segment(&seg.path);
                None
            }
        };

        // Through fleetd-infra's opener, not std::fs: this is a state file, and the base crate owns carrying an unreadable
        // entry as an answer instead of letting a substituted FIFO or symlink decide (`fail-open-reads`).
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        let mut file = match fleetd_infra::fs::open_no_follow(&seg.path, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                evict_scan_segment(&seg.path);
                continue;
            }
            Err(e) => {
                evict_scan_segment(&seg.path);
                return Err(format!("{} does not read: {e}", seg.path.display()));
            }
        };
        let meta = file.metadata().map_err(|e| format!("{}: {e}", seg.path.display()))?;
        if !meta.is_file() {
            evict_scan_segment(&seg.path);
            return Err(format!("{} is not a regular file", seg.path.display()));
        }
        let flen = meta.len();
        let (fstamp, _) = fleetd_infra::filecache::meta_stamp(&meta);

        // Incremental O(delta) append fast path for active segments (64-byte tail-probe verified).
        if let Some(ScanAppendCandidate {
            stamp: prev_stamp,
            cursor: prev_cursor,
            probe: prev_probe,
            mut covered_since,
            mut max_row_ts,
            base_offset,
            mut rows,
        }) = append_candidate
        {
            let probe_len = prev_probe.len();
            let same_inode = fstamp.dev == prev_stamp.dev && fstamp.ino == prev_stamp.ino;
            let span = flen.saturating_sub(base_offset);
            if same_inode
                && (flen > prev_cursor || (flen == prev_cursor && fstamp == prev_stamp))
                && probe_len > 0
                && prev_cursor >= probe_len as u64
                && total_span.saturating_add(span) <= SPAN_MAX_BYTES
            {
                let read_start = prev_cursor - probe_len as u64;
                let need_u64 = flen - read_start;
                // Bound patch allocation to the cache's own byte cap; larger deltas fall back
                // to the streaming BufReader path below rather than allocating up to SPAN_MAX_BYTES.
                if let Some(need) = usize::try_from(need_u64).ok().filter(|&n| n <= SCAN_CACHE_MAX_BYTES) {
                    let mut patch = vec![0u8; need];
                    if file.seek(SeekFrom::Start(read_start)).is_ok()
                        && file.read_exact(&mut patch).is_ok()
                        && patch[..probe_len] == prev_probe[..]
                    {
                        let delta = &patch[probe_len..];
                        let complete_len = if delta.is_empty() {
                            0
                        } else if delta.ends_with(b"\n") {
                            delta.len()
                        } else {
                            // Partial trailing line: fall back to exact full scan so we never drop a line.
                            usize::MAX
                        };
                        if complete_len != usize::MAX {
                            let mut clean = true;
                            if complete_len > 0 {
                                if let Ok(text) = std::str::from_utf8(&delta[..complete_len]) {
                                    for line in text.lines() {
                                        match parse_usage_line(line) {
                                            Ok(Some(r)) => {
                                                let w = r.when();
                                                max_row_ts = Some(max_row_ts.map_or(w, |m| m.max(w)));
                                                if w >= covered_since {
                                                    rows.push(r);
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(()) => {
                                                clean = false;
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    clean = false;
                                }
                            }
                            if clean {
                                if rows.len() > SCAN_CACHE_MAX_EVENTS_PER_FILE {
                                    rows.retain(|r| r.when() >= since);
                                    covered_since = since;
                                }
                                total_span = total_span.saturating_add(span);
                                for row in &rows {
                                    apply_cached_row(row, since, now, &mut saw_read_rows, &mut seats);
                                }
                                let new_cursor = prev_cursor + complete_len as u64;
                                let probe_slice = &patch[..probe_len + complete_len];
                                let keep_p = PROXY429_PROBE_BYTES.min(probe_slice.len());
                                let new_probe = probe_slice[probe_slice.len() - keep_p..].to_vec();
                                let approx_bytes = seg_approx_bytes(&seg.path, new_probe.len(), &rows);
                                if std::fs::symlink_metadata(&seg.path)
                                    .is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == fstamp)
                                {
                                    if let Ok(mut cache) = scan_window_cache().lock() {
                                        cache.insert(
                                            seg.path.clone(),
                                            CachedSegment {
                                                tick: 0,
                                                stamp: fstamp,
                                                cursor: new_cursor,
                                                tail_probe: new_probe,
                                                covered_since,
                                                max_row_ts,
                                                base_offset,
                                                rows,
                                                approx_bytes,
                                            },
                                        );
                                    }
                                }
                                continue;
                            }
                        }
                    }
                }
            }
            if let Ok(mut cache) = scan_window_cache().lock() {
                cache.remove(&seg.path);
            }
        }

        let start = if seg.day.is_none() || seg.day == Some(floor_day) {
            // Bisect from the newest offset whose clock is at least `since`, so a gigabyte ledger costs a tail, not a scan.
            fleetd_infra::tail::seek_since(&mut file, flen, since, 65_536, 64, row_ts)
                .map_err(|e| format!("{}: {e}", seg.path.display()))?
        } else {
            0
        };
        total_span = total_span.saturating_add(flen.saturating_sub(start));
        if total_span > SPAN_MAX_BYTES {
            return Err(format!("{}: the last {}s reach back {total_span} bytes, past the {SPAN_MAX_BYTES}-byte bound",
                               seg.path.display(), window_s as i64));
        }
        // The bisection probes can move the cursor even when the chosen offset is zero.
        file.seek(SeekFrom::Start(start)).map_err(|e| format!("{}: {e}", seg.path.display()))?;
        let mut seg_unparsed = 0i64;
        let mut cached_rows = Vec::new();
        let mut max_row_ts: Option<f64> = None;
        let mut cache_ok = true;
        let mut pos = start;
        let mut ended_with_nl = flen == start;
        let mut tail_ring = Vec::with_capacity(PROXY429_PROBE_BYTES * 2);
        let mut reader = BufReader::new(file);
        let mut raw_line = Vec::new();
        loop {
            raw_line.clear();
            let n = reader.read_until(b'\n', &mut raw_line).map_err(|e| format!("{}: {e}", seg.path.display()))?;
            if n == 0 {
                break;
            }
            pos = pos.saturating_add(n as u64);
            ended_with_nl = raw_line.ends_with(b"\n");
            if raw_line.len() >= PROXY429_PROBE_BYTES {
                tail_ring.clear();
                tail_ring.extend_from_slice(&raw_line[raw_line.len() - PROXY429_PROBE_BYTES..]);
            } else {
                tail_ring.extend_from_slice(&raw_line);
                if tail_ring.len() > PROXY429_PROBE_BYTES {
                    let drop = tail_ring.len() - PROXY429_PROBE_BYTES;
                    tail_ring.drain(..drop);
                }
            }
            let trimmed_bytes = raw_line
                .strip_suffix(b"\n")
                .unwrap_or(&raw_line);
            let trimmed_bytes = trimmed_bytes.strip_suffix(b"\r").unwrap_or(trimmed_bytes);
            let line = std::str::from_utf8(trimmed_bytes)
                .map_err(|e| format!("{}: {e}", seg.path.display()))?;
            match parse_usage_line(line) {
                Ok(Some(row)) => {
                    let w = row.when();
                    max_row_ts = Some(max_row_ts.map_or(w, |m| m.max(w)));
                    apply_cached_row(&row, since, now, &mut saw_read_rows, &mut seats);
                    if cache_ok && w >= since {
                        if cached_rows.len() < SCAN_CACHE_MAX_EVENTS_PER_FILE {
                            cached_rows.push(row);
                        } else {
                            cache_ok = false;
                        }
                    }
                }
                Ok(None) => {}
                Err(()) => {
                    seg_unparsed += 1;
                    cache_ok = false;
                }
            }
        }
        if start == flen {
            if flen == 0 {
                max_row_ts = Some(f64::NEG_INFINITY);
            } else {
                let mut f = reader.into_inner();
                max_row_ts = last_line_ts(&mut f, flen);
            }
        }
        unparsed += seg_unparsed;
        if cache_ok
            && seg_unparsed == 0
            && ended_with_nl
            && pos == flen
            && pre_meta == Some(fstamp)
            && std::fs::symlink_metadata(&seg.path)
                .is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == fstamp)
        {
            let approx_bytes = seg_approx_bytes(&seg.path, tail_ring.len(), &cached_rows);
            if let Ok(mut cache) = scan_window_cache().lock() {
                cache.insert(
                    seg.path.clone(),
                    CachedSegment {
                        tick: 0,
                        stamp: fstamp,
                        cursor: pos,
                        tail_probe: tail_ring,
                        covered_since: since,
                        max_row_ts,
                        base_offset: start,
                        rows: cached_rows,
                        approx_bytes,
                    },
                );
            }
        }
    }
    Ok(WindowScan { window_min, window_s: window_s as i64, unparsed, saw_read_rows, seats })
}

/// Whether a 429 the seat's proxy answered refused the seat's own rate: a per-minute, per-model or key rate limit, the
/// refusal a narrower width cures. Not one: fleet's own key gate pacing a send, the provider's own overload (not a limit
/// the seat's traffic passed; key429's `limit_kind`), or a usage, balance or quota wall, which stays out until its reset
/// whatever the width and which the burn modes already read.
pub(crate) fn rate_refusal(body: &str) -> bool {
    if fleetd_seats::health::gate(body).is_some() {
        return false;
    }
    let low = body.to_ascii_lowercase();
    if ["usage limit", "usage_limit", "usagelimit", "balance", "quota"].iter().any(|w| low.contains(w)) {
        return false;
    }
    crate::key429::proxylog::limit_kind(body) != crate::key429::proxylog::OVERLOAD
}

/// Each seat's rate refusals ([`rate_refusal`]) and requests over the last `window_min` minutes of `proxy-usage.jsonl`, in
/// one streamed pass: `{seat: (refused, requests)}` for every seat with a row in the window, or why the ledger did not read.
pub fn refusals(state_root: &Path, now: f64, window_min: i64) -> Result<BTreeMap<String, (i64, i64)>, String> {
    let scan = scan_window(state_root, now, window_min)?;
    Ok(scan.seats.into_iter().filter(|(_, c)| c.requests > 0).map(|(seat, c)| (seat, (c.refused, c.requests))).collect())
}

fn proxy_unread_why(status: &str, reason: Option<&str>) -> String {
    reason.map_or_else(|| format!("proxy unread ({status})"), |r| format!("proxy unread ({status}: {r})"))
}

/// The UNKNOWN verdict: every count None, the reason named. Never a 0 standing in for a log that did not answer.
pub fn unknown_value(seat: Option<&str>, why: impl Into<String>, window_min: i64) -> Value {
    json!({"seat": seat, "state": "UNKNOWN", "why": why.into(), "reached": Value::Null, "requests": Value::Null,
           "window_min": window_min, "rate": Value::Null, "source": LEDGER})
}

/// A measured absence of a proxy (e.g. a native `claude-native` seat): distinct from `0` and from `UNKNOWN`.
pub fn no_proxy_value(seat: &str, why: impl Into<String>, window_min: i64) -> Value {
    json!({"seat": seat, "state": "no_proxy", "why": why.into(), "reached": Value::Null, "requests": Value::Null,
           "window_min": window_min, "rate": Value::Null, "source": LEDGER})
}

fn measured_value(seat: &str, reached: i64, requests: i64, last_at: Option<f64>, scan: &WindowScan) -> Value {
    json!({"seat": seat, "state": "measured", "why": Value::Null, "reached": reached, "requests": requests,
           "window_min": scan.window_min, "window_s": scan.window_s, "unparsed": scan.unparsed, "last_at": last_at,
           "rate": rate_text(reached, requests), "source": format!("{LEDGER}, the window's own rows")})
}

/// One seat's reading: the rate with both its parts, or UNKNOWN naming why.
pub fn read(state_root: &Path, seat: &str, now: f64, window_min: i64) -> Value {
    let scan = match scan_window(state_root, now, window_min) {
        Ok(s) => s,
        Err(why) => return unknown_value(None, why, window_min),
    };
    let counts = scan.seats.get(seat);
    let requests = counts.map_or(0, |c| c.requests);
    if requests == 0 {
        if let Some((_, false, status, reason)) = counts.and_then(|c| c.last_read.as_ref()) {
            return unknown_value(Some(seat), proxy_unread_why(status, reason.as_deref()), scan.window_min);
        }
    }
    measured_value(seat, counts.map_or(0, |c| c.reached), requests, counts.and_then(|c| c.last_at), &scan)
}

fn project_read_many(scan: &WindowScan, seats: &[String]) -> BTreeMap<String, Value> {
    seats.iter().map(|seat| {
        let counts = scan.seats.get(seat);
        let val = match counts {
            Some(c) if c.requests > 0 => measured_value(seat, c.reached, c.requests, c.last_at, scan),
            Some(SeatCounts { last_read: Some((_, false, status, reason)), .. }) => {
                unknown_value(Some(seat), proxy_unread_why(status, reason.as_deref()), scan.window_min)
            }
            _ if scan.saw_read_rows && counts.and_then(|c| c.last_read.as_ref()).is_none() => unknown_value(
                Some(seat), format!("no proxy read for {seat} in {LEDGER} over the last {} min", scan.window_min), scan.window_min,
            ),
            _ => json!({"seat": seat, "state": "no_traffic", "why": format!("no requests in the last {} min", scan.window_min),
                        "reached": Value::Null, "requests": 0, "window_min": scan.window_min, "window_s": scan.window_s,
                        "unparsed": scan.unparsed, "last_at": Value::Null, "rate": rate_text(0, 0),
                        "source": format!("{LEDGER}, the window's own rows")}),
        };
        (seat.clone(), val)
    }).collect()
}

fn project_widths(scan: &WindowScan, seats: &[String], now: f64) -> BTreeMap<String, Width> {
    seats.iter().map(|seat| {
        let w = match scan.seats.get(seat) {
            Some(c) if c.requests > 0 => Width::Measured { errors: c.reached, calls: c.requests, window_s: scan.window_s, measured_at: c.last_at.unwrap_or(now) },
            Some(c) if c.requests == 0 && c.last_read.is_none() => Width::NoTraffic { window_s: scan.window_s },
            Some(SeatCounts { last_read: Some((_, false, status, reason)), .. }) => Width::Unread(proxy_unread_why(status, reason.as_deref())),
            _ => Width::NoTraffic { window_s: scan.window_s },
        };
        (seat.clone(), w)
    }).collect()
}

/// Many seats' board readings in one ledger pass, keeping real `0` (`requests > 0`), `no_traffic` (`requests == 0` on a
/// cleanly read proxy), and `UNKNOWN` (unread ledger, `UNREADABLE` proxy read, or unpolled seat in an active meter window)
/// strictly distinct.
pub fn read_many(state_root: &Path, seats: &[String], now: f64, window_min: i64) -> BTreeMap<String, Value> {
    let scan = match scan_window(state_root, now, window_min) {
        Ok(s) => s,
        Err(why) => return seats.iter().map(|s| (s.clone(), unknown_value(Some(s), why.clone(), window_min))).collect(),
    };
    project_read_many(&scan, seats)
}

/// Compute both `read_many` and `widths` over one shared `scan_window` pass when their window lengths match
/// (eliminating the duplicate `proxy-usage.jsonl` pass inside `fleet capacity board`).
pub fn read_many_and_widths(
    state_root: &Path,
    s: &crate::settings::Settings,
    seats: &[String],
    now: f64,
    window_min: i64,
) -> (BTreeMap<String, Value>, BTreeMap<String, Width>) {
    let width_min = s.number("proxy429.window_min").unwrap_or(DEFAULT_WINDOW_MIN as f64).max(1.0) as i64;
    let first = scan_window(state_root, now, window_min);
    let reached = match &first {
        Ok(scan) => project_read_many(scan, seats),
        Err(why) => seats.iter().map(|seat| (seat.clone(), unknown_value(Some(seat), why.clone(), window_min))).collect(),
    };
    let widths_map = if width_min == window_min.max(1) {
        match &first {
            Ok(scan) => project_widths(scan, seats, now),
            Err(why) => seats.iter().map(|seat| (seat.clone(), Width::Unread(why.clone()))).collect(),
        }
    } else {
        widths(state_root, s, seats, now)
    };
    (reached, widths_map)
}

fn rate_text(reached: i64, requests: i64) -> String {
    if requests <= 0 { format!("{reached} of no requests") }
    else { format!("{reached} of {requests} requests, {:.3}%", 100.0 * reached as f64 / requests as f64) }
}

/// A row's own clock, for the bisection.
fn row_ts(line: &[u8]) -> Option<f64> {
    let row = fleetd_infra::json::decode::<Value>(line).ok()?;
    row["at"].as_f64().or_else(|| row["ts"].as_f64())
}

/// Newest timestamp from the final complete line within the last 64 KiB of a segment, used when
/// `seek_since` lands at EOF so wider subsequent windows skip re-bisecting stale legacy ledgers.
fn last_line_ts(file: &mut std::fs::File, flen: u64) -> Option<f64> {
    let back = flen.min(65_536);
    let from = flen - back;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut buf = Vec::with_capacity(back as usize);
    file.take(back).read_to_end(&mut buf).ok()?;
    let slice = if from > 0 {
        let nl = buf.iter().position(|&b| b == b'\n')?;
        &buf[nl + 1..]
    } else {
        &buf[..]
    };
    for raw in slice.rsplit(|&b| b == b'\n') {
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        if trimmed.is_empty() {
            continue;
        }
        if let Some(ts) = row_ts(trimmed) {
            return Some(ts);
        }
    }
    None
}

/// Every requested seat's reading in one pass over the ledger: the shape `familylanes::Activity` consumes.
pub fn activity(state_root: &Path, now: f64, window_min: i64) -> SeatActivity {
    activity_of(state_root, &[], now, window_min)
}

/// `activity` for a named seat list (the caller's), the form `gone_activity` hands in.
pub fn activity_of(state_root: &Path, seats: &[String], now: f64, window_min: i64) -> SeatActivity {
    let scan = match scan_window(state_root, now, window_min) {
        Ok(s) => s,
        Err(why) => return seats.iter().map(|s| (s.clone(), (None, why.clone()))).collect(),
    };
    seats.iter().map(|seat| {
        let act = match scan.seats.get(seat) {
            Some(c) if c.requests > 0 => (Some(true), format!("{} requests in the window", c.requests)),
            Some(SeatCounts { last_read: Some((_, false, status, reason)), .. }) => {
                (None, proxy_unread_why(status, reason.as_deref()))
            }
            _ => (Some(false), "0 of no requests in the window".to_owned()),
        };
        (seat.clone(), act)
    }).collect()
}



/// What a seat's proxy last answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Last {
    /// The status of its newest FINAL answer, or None when its log and journal read and hold none.
    Answer(Option<u16>),
    /// Its record declares a harness that runs no proxy, and its folder is no sidecar: a measured absence.
    NoProxy(String),
    /// Neither its log nor its journal read: UNKNOWN, why.
    Unread(String),
}

const REFUSED_UPSTREAM: [&str; 9] = ["client_attestation_denied", " 401", " 403", "balance exhausted", "revoked", "disabled",
                                    "invalid api key", "Unauthorized", "Forbidden"];
const CHUNK: u64 = 65_536;

fn final_status(line: &str) -> Option<Option<u16>> {
    match crate::key429::proxylog::answer(line) {
        Some((crate::key429::proxylog::Kind::Final, status, _)) => Some(
            if line.contains("auth_unavailable") && REFUSED_UPSTREAM.iter().any(|w| line.contains(w)) { Some(401) } else { status }),
        _ => None,
    }
}

/// The newest FINAL answer among `lines`, or None when they hold none.
fn newest<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Option<u16>> {
    lines.filter_map(final_status).last()
}

/// The newest FINAL answer among raw bytes starting at `base_offset`, returning `(status, line_start_offset)`.
fn newest_with_offset(bytes: &[u8], base_offset: u64) -> Option<(Option<u16>, u64)> {
    let mut best = None;
    let mut rel = 0u64;
    for raw_line in bytes.split_inclusive(|&b| b == b'\n') {
        let trimmed = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        let text = String::from_utf8_lossy(trimmed);
        if let Some(got) = final_status(&text) {
            best = Some((got, base_offset + rel));
        }
        rel += raw_line.len() as u64;
    }
    best
}

struct FileLastScan {
    found: Option<(Option<u16>, u64)>,
    mtime_s: f64,
    tail_probe: Vec<u8>,
}

fn file_last_scan(
    f: &mut std::fs::File,
    path: &Path,
    size: u64,
    mtime: f64,
    eff_most: u64,
) -> Result<FileLastScan, String> {
    let said = |e: std::io::Error| format!("proxy log {} did not read ({})", path.display(), fleetd_infra::unit_census::io_class(&e));
    let floor = size.saturating_sub(eff_most);
    let mut end = size;
    let mut tail_probe = Vec::new();
    while end > floor {
        let start = end.saturating_sub(CHUNK).max(floor);
        let want = end - start;
        f.seek(SeekFrom::Start(start)).map_err(said)?;
        let mut bytes = Vec::with_capacity(want.min(1 << 24) as usize);
        f.by_ref().take(want).read_to_end(&mut bytes).map_err(said)?;
        if end == size {
            let keep_p = PROXY429_PROBE_BYTES.min(bytes.len());
            tail_probe = bytes[bytes.len() - keep_p..].to_vec();
        }
        // A chunk's first line is a fragment unless the chunk begins the file; the next chunk back reads it whole.
        let (body, body_base) = if start == 0 {
            (&bytes[..], 0u64)
        } else if let Some(nl) = bytes.iter().position(|&b| b == b'\n') {
            (&bytes[nl + 1..], start + nl as u64 + 1)
        } else {
            (&[][..], end)
        };
        if let Some(got) = newest_with_offset(body, body_base) {
            return Ok(FileLastScan { found: Some(got), mtime_s: mtime, tail_probe });
        }
        // The next chunk back ends just past this one's first newline, so the fragment it began with reads whole; a line
        // longer than a chunk is no proxy answer and is passed over.
        let next = start + bytes.iter().position(|&b| b == b'\n').map_or(0, |i| i as u64 + 1);
        end = if start > 0 && next < end { next } else { start };
    }
    Ok(FileLastScan { found: None, mtime_s: mtime, tail_probe })
}

fn file_last(path: &Path, most: u64) -> Result<(Option<Option<u16>>, f64), String> {
    let eff_most = most.max(CHUNK);
    let key = (path.to_path_buf(), eff_most);
    let mut append_candidate: Option<FileLastAppendCandidate> = None;
    let pre = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            if let Ok(mut cache) = file_last_cache().lock() {
                if let Some(entry) = cache.entries.get(&key) {
                    if settled && entry.stamp == stamp {
                        let out = (entry.answer, entry.mtime_s);
                        cache.tick = cache.tick.wrapping_add(1);
                        let tick = cache.tick;
                        if let Some(entry_mut) = cache.entries.get_mut(&key) {
                            entry_mut.tick = tick;
                        }
                        return Ok(out);
                    }
                    let same_inode = entry.stamp.dev == stamp.dev && entry.stamp.ino == stamp.ino;
                    let grew_or_same_stamp =
                        stamp.len > entry.stamp.len || (stamp.len == entry.stamp.len && entry.stamp == stamp);
                    let delta = stamp.len.saturating_sub(entry.stamp.len);
                    if same_inode
                        && grew_or_same_stamp
                        && delta < eff_most
                        && !entry.tail_probe.is_empty()
                        && entry.tail_probe.ends_with(b"\n")
                        && entry.stamp.len >= entry.tail_probe.len() as u64
                    {
                        append_candidate = Some(FileLastAppendCandidate {
                            stamp: entry.stamp,
                            probe: entry.tail_probe.clone(),
                            answer: entry.answer,
                            answer_offset: entry.answer_offset,
                        });
                    }
                }
            }
            Some(stamp)
        }
        _ => {
            evict_file_last(&key);
            None
        }
    };

    let said = |e: std::io::Error| format!("proxy log {} did not read ({})", path.display(), fleetd_infra::unit_census::io_class(&e));
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut f = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) => {
            evict_file_last(&key);
            return Err(said(e));
        }
    };
    let meta = f.metadata().map_err(said)?;
    if !meta.file_type().is_file() {
        evict_file_last(&key);
        return Err(format!("proxy log {} is not a regular file", path.display()));
    }
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64());
    let (fstamp, _) = fleetd_infra::filecache::meta_stamp(&meta);

    if let Some(FileLastAppendCandidate {
        stamp: prev_stamp,
        probe: prev_probe,
        answer: prev_answer,
        answer_offset: prev_offset,
    }) = append_candidate
    {
        let same_inode = fstamp.dev == prev_stamp.dev && fstamp.ino == prev_stamp.ino;
        let probe_len = prev_probe.len();
        if same_inode
            && (size > prev_stamp.len || (size == prev_stamp.len && fstamp == prev_stamp))
            && probe_len > 0
            && prev_stamp.len >= probe_len as u64
        {
            let delta = size - prev_stamp.len;
            if delta < eff_most {
                let read_start = prev_stamp.len - probe_len as u64;
                if let Ok(need) = usize::try_from(size - read_start) {
                    let mut patch = vec![0u8; need];
                    if f.seek(SeekFrom::Start(read_start)).is_ok()
                        && f.read_exact(&mut patch).is_ok()
                        && patch[..probe_len] == prev_probe[..]
                    {
                        let appended = &patch[probe_len..];
                        let keep_p = PROXY429_PROBE_BYTES.min(patch.len());
                        let new_probe = patch[patch.len() - keep_p..].to_vec();
                        let new_floor = size.saturating_sub(eff_most);
                        let resolved = match newest_with_offset(appended, prev_stamp.len) {
                            Some((got, off)) => Some((Some(got), Some(off))),
                            None if prev_answer.is_none() => Some((None, None)),
                            None if prev_offset.is_some_and(|off| off > new_floor || (new_floor == 0 && off == 0)) => {
                                Some((prev_answer, prev_offset))
                            }
                            None => None,
                        };
                        if let Some((answer, answer_offset)) = resolved {
                            if std::fs::symlink_metadata(path)
                                .is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == fstamp)
                            {
                                if let Ok(mut cache) = file_last_cache().lock() {
                                    cache.insert(
                                        key,
                                        CachedFileLast {
                                            tick: 0,
                                            stamp: fstamp,
                                            tail_probe: new_probe,
                                            answer,
                                            answer_offset,
                                            mtime_s: mtime,
                                        },
                                    );
                                }
                            }
                            return Ok((answer, mtime));
                        }
                    }
                }
            }
        }
        if let Ok(mut cache) = file_last_cache().lock() {
            cache.entries.remove(&key);
        }
    }

    let FileLastScan { found, mtime_s, tail_probe } = file_last_scan(&mut f, path, size, mtime, eff_most)?;
    let (answer, answer_offset) = match found {
        Some((got, off)) => (Some(got), Some(off)),
        None => (None, None),
    };
    if pre == Some(fstamp)
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == fstamp)
    {
        if let Ok(mut cache) = file_last_cache().lock() {
            cache.insert(
                key,
                CachedFileLast {
                    tick: 0,
                    stamp: fstamp,
                    tail_probe,
                    answer,
                    answer_offset,
                    mtime_s,
                },
            );
        }
    }
    Ok((answer, mtime_s))
}

pub fn last_answers(root: &Path, s: &crate::settings::Settings, seats: &[(String, Option<&Value>)], now: f64) -> BTreeMap<String, Last> {
    last_answers_with(root, s, seats, now, crate::key429::proxylog::real_run())
}

fn last_answers_with(
    root: &Path,
    s: &crate::settings::Settings,
    seats: &[(String, Option<&Value>)],
    now: f64,
    run: crate::key429::proxylog::Run,
) -> BTreeMap<String, Last> {
    use crate::key429::{proxylog, seat_folder, sidecar_directory, PROXY_HARNESS};
    let seats_root = s.path(root, "planner.seats_dir");
    let log_name = Some(s.text("proxyanswers.log_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "proxy.log".into());
    let most = s.number("proxy429.tail_bytes").unwrap_or(4_194_304.0).max(0.0) as u64;
    let mut out = BTreeMap::new();
    let mut folders: BTreeMap<String, std::path::PathBuf> = BTreeMap::new();
    for (seat, rec) in seats {
        static NULL: Value = Value::Null;
        let rec = rec.unwrap_or(&NULL);
        let harness = rec["harness"].as_str().filter(|h| !h.is_empty());
        let sidecar = sidecar_directory(rec, seat, &seats_root);
        if sidecar.is_none() && harness.is_some_and(|h| h != PROXY_HARNESS) {
            out.insert(seat.clone(), Last::NoProxy(format!("seat {seat} runs harness {}: it has no proxy", harness.unwrap_or_default())));
            continue;
        }
        let Some(folder) = sidecar.or_else(|| seat_folder(rec, seat, &seats_root)) else {
            out.insert(seat.clone(), Last::Unread(format!("{seat:?} is no seat name, so it names no folder under {}", seats_root.display())));
            continue;
        };
        folders.insert(seat.clone(), folder);
    }
    let window = s.number("proxy429.window_min").unwrap_or(DEFAULT_WINDOW_MIN as f64).max(1.0) * 60.0;
    let journal: Option<Result<BTreeMap<std::path::PathBuf, Vec<String>>, String>> = s.flag("proxy429.journal").then(|| {
        let dirs: Vec<std::path::PathBuf> = folders.values().cloned().collect();
        proxylog::Units::new(run.clone(), proxylog::unit_patterns(&s.words("proxyaddr.units")), false).of(&dirs, now)
            .and_then(|units| {
                let names: Vec<String> = units.values().cloned().collect();
                let (lines, _) = proxylog::journal_entries(&run, &names, now - window, now, None)?;
                Ok(units.into_iter().map(|(dir, unit)| (dir, lines.get(&unit).cloned().unwrap_or_default())).collect())
            })
    });
    for (seat, dir) in folders {
        let file = file_last(&dir.join(&log_name), most);
        let last = match (&journal, file) {
            (Some(Ok(j)), file) => match j.get(&dir).and_then(|lines| newest(lines.iter().map(String::as_str))) {
                Some(got) => Last::Answer(got),
                None => match file {
                    Ok((got, _)) => Last::Answer(got.flatten()),
                    Err(why) => Last::Unread(why),
                },
            },
            (None, Ok((got, _))) => Last::Answer(got.flatten()),
            (Some(Err(_)), Ok((Some(got), mtime))) if mtime >= now - window => Last::Answer(got),
            (Some(Err(jwhy)), Ok(_)) => Last::Unread(format!("its proxy log answered nothing in the window; and its unit's journal did not read ({jwhy})")),
            (Some(Err(jwhy)), Err(why)) => Last::Unread(format!("{why}; and its unit's journal did not read ({jwhy})")),
            (None, Err(why)) => Last::Unread(why),
        };
        out.insert(seat, last);
    }
    out
}


/// The proxy-log width follower's reading of one seat over `proxy429.window_min`: the window's own request and 429 counts.
/// `measured` when the ledger read and holds the seat's rows, `no_traffic` when it read cleanly and holds none, `unread`
/// (why) when it could not answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Width {
    Measured { errors: i64, calls: i64, window_s: i64, measured_at: f64 },
    NoTraffic { window_s: i64 },
    Unread(String),
}

/// Every seat's width follower reading in one ledger pass over `proxy-usage.jsonl`.
pub fn widths(root: &Path, s: &crate::settings::Settings, seats: &[String], now: f64) -> BTreeMap<String, Width> {
    let window_min = s.number("proxy429.window_min").unwrap_or(DEFAULT_WINDOW_MIN as f64).max(1.0) as i64;
    let scan = match scan_window(root, now, window_min) {
        Ok(s) => s,
        Err(why) => return seats.iter().map(|seat| (seat.clone(), Width::Unread(why.clone()))).collect(),
    };
    project_widths(&scan, seats, now)
}

/// The width follower's evidence for the board's `width_evidence` column: `{"state": "measured", "errors", "calls",
/// "window_s", "measured_at"}` when measured, `{"state": "no_traffic", ...}` on a cleanly read empty window, and
/// `{"state": "UNKNOWN", "why"}` when the ledger could not answer.
pub fn width_evidence(width: &Width) -> Value {
    match width {
        Width::Measured { errors, calls, window_s, measured_at } =>
            json!({"state": "measured", "errors": errors, "calls": calls, "window_s": window_s, "measured_at": measured_at}),
        Width::NoTraffic { window_s } => json!({"state": "no_traffic", "errors": 0, "calls": 0, "window_s": window_s}),
        Width::Unread(why) => json!({"state": "UNKNOWN", "why": why}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key429::proxylog::Done;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleet-proxy429-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn journal_active_empty_journal_and_unreadable_log_returns_unread() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = temp_dir("jempty");
        let seat_dir = root.join("seats/seat-a");
        std::fs::create_dir_all(&seat_dir).unwrap();
        let cfg = seat_dir.join("config.yaml");
        std::fs::write(&cfg, "port: 18080\n").unwrap();
        // proxy.log intentionally absent (unreadable) while journal is on and answers empty.
        std::fs::write(root.join("settings.json"), json!({"proxy429.journal": true}).to_string()).unwrap();
        let s = crate::settings::Settings::load(&root).unwrap();
        assert!(s.flag("proxy429.journal"), "proxy429.journal must be enabled");
        let cfg_str = cfg.display().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let run: crate::key429::proxylog::Run = Arc::new(move |argv, _| {
            calls_c.fetch_add(1, Ordering::Relaxed);
            if argv.first().map(String::as_str) == Some("systemctl") {
                Ok(Done {
                    code: 0,
                    stdout: format!("Id=fleet-proxy-a.service\nExecStart={{ path=/bin/proxy ; argv[]=/bin/proxy -config {cfg_str} ; }}\n"),
                })
            } else {
                Ok(Done { code: 0, stdout: String::new() })
            }
        });
        let seats = vec![("seat-a".to_owned(), None)];
        let got = last_answers_with(&root, &s, &seats, 1_800_000_000.0, run);
        assert!(calls.load(Ordering::Relaxed) >= 2, "journal path must invoke systemctl + journalctl");
        match got.get("seat-a") {
            Some(Last::Unread(why)) => assert!(why.contains("proxy.log"), "reason names proxy.log: {why}"),
            other => panic!("empty journal + unreadable proxy.log must be Last::Unread, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_last_refuses_fifo() {
        let dir = temp_dir("fifo");
        let fifo = dir.join("fifo.log");
        let st = std::process::Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(st.success(), "mkfifo failed");
        let err = file_last(&fifo, 4 << 20).expect_err("file_last must reject FIFO with Err");
        assert!(err.contains("not a regular file"), "unexpected FIFO error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_last_preserves_utf8_boundary_offset() {
        let dir = temp_dir("utf8");
        // Valid UTF-8 file where a 4-byte char straddles the 64 KiB chunk boundary `start`
        // so lossy UTF-8 replacement expands 3 trailing bytes to 9 bytes (+6), pushing
        // `text.find('\n')` past `end` if lossy offsets are used instead of raw byte offsets.
        let log = dir.join("utf8.log");
        let prefix_pad = format!("{}\n", "z".repeat(4096));
        let head = "[2026-12-07 10:00:00] gin_logger.go:177] 401 | 1ms | 127.0.0.1 | POST \"/v1/messages\" ";
        let suffix_len = (CHUNK as usize) - 6; // raw '\n' at bytes[CHUNK - 6] (65530), trailing "tail\n" is 5 bytes
        let filler_len = suffix_len - 3 - head.len(); // 3 trailing bytes of crab emoji + head + filler
        let mut content = Vec::new();
        content.extend_from_slice(prefix_pad.as_bytes());
        content.extend_from_slice(b"x ");
        content.extend_from_slice("🦀".as_bytes()); // 0xF0 at start-1; 0x9F 0xA6 0x80 at start..start+3
        content.extend_from_slice(head.as_bytes());
        content.resize(content.len() + filler_len, b'a');
        content.push(b'\n');
        content.extend_from_slice(b"tail\n");
        assert!(std::str::from_utf8(&content).is_ok(), "fixture must be valid UTF-8");
        std::fs::write(&log, &content).unwrap();

        let (got, _) = file_last(&log, 4 << 20).expect("utf8 log reads");
        assert_eq!(
            got,
            Some(Some(401)),
            "4-byte UTF-8 straddling 64 KiB boundary must preserve raw byte offset and find FINAL 401"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widths_reads_the_window_own_request_and_429_counts() {
        let dir = temp_dir("widths");
        let now = 1_800_000_000.0;
        let window_min = 3i64;
        let since = now - (window_min as f64) * 60.0;
        // Three requests for seat-a in the window, one a 429; one older request outside the window.
        let rows = [
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": now - 10.0, "at": now - 10.0, "fail": {"status_code": 200}}),
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": now - 20.0, "at": now - 20.0, "fail": {"status_code": 429}}),
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": now - 30.0, "at": now - 30.0, "fail": {"status_code": 200}}),
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": since - 3600.0, "at": since - 3600.0, "fail": {"status_code": 200}}),
        ];
        let mut text = String::new();
        for r in &rows {
            text.push_str(&fleetd_infra::json::encode_compact_sorted(r).unwrap());
            text.push('\n');
        }
        std::fs::write(dir.join(LEDGER), &text).unwrap();
        let s = crate::settings::Settings::load(&dir).unwrap();
        let got = widths(&dir, &s, &["seat-a".to_owned()], now);
        match got.get("seat-a") {
            Some(Width::Measured { errors, calls, window_s, measured_at }) => {
                assert_eq!(*errors, 1, "one 429 among the window's rows: {got:?}");
                assert_eq!(*calls, 3, "the three in-window requests, the older one dropped: {got:?}");
                assert_eq!(*window_s, window_min * 60, "window_s is the window in seconds");
                assert!(*measured_at >= now - 30.0 && *measured_at <= now, "measured_at is the newest row's clock: {measured_at}");
            }
            other => panic!("seat-a must read measured, got {other:?}"),
        }
        let ev = width_evidence(got.get("seat-a").unwrap());
        assert_eq!(ev["state"], json!("measured"));
        assert_eq!(ev["errors"], json!(1));
        assert_eq!(ev["calls"], json!(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widths_says_unread_when_the_ledger_does_not_read() {
        let dir = temp_dir("widths-unread");
        let s = crate::settings::Settings::load(&dir).unwrap();
        let got = widths(&dir, &s, &["seat-a".to_owned()], 1_800_000_000.0);
        match got.get("seat-a") {
            Some(Width::Unread(why)) => assert!(why.contains(LEDGER), "the reason names the ledger: {why}"),
            other => panic!("an absent ledger must read Unread, got {other:?}"),
        }
        let ev = width_evidence(got.get("seat-a").unwrap());
        assert_eq!(ev["state"], json!("UNKNOWN"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_window_steady_rchar_is_o_delta_and_fail_closed() {
        use std::io::Write;
        use std::time::{Duration, SystemTime};

        let dir = temp_dir("scan-window-rchar");
        let base_now = 1_797_681_600.0_f64;
        let old_ts = base_now - 3.0 * 86_400.0; // 3 days earlier (historical proxy-usage.jsonl)

        let row_line = |seat: &str, ts: f64, code: i64, pad: Option<&str>| -> String {
            let mut obj = serde_json::Map::new();
            obj.insert("v".into(), json!(1));
            obj.insert("kind".into(), json!("request"));
            obj.insert("seat".into(), json!(seat));
            obj.insert("ts".into(), json!(ts));
            obj.insert("at".into(), json!(ts));
            if let Some(p) = pad {
                obj.insert("pad".into(), json!(p));
            }
            obj.insert("fail".into(), json!({"status_code": code}));
            format!("{}\n", Value::Object(obj))
        };

        // 1. Seed a ~3 MiB historical settled `proxy-usage.jsonl` whose newest row is 3 days old.
        let hist_path = dir.join(LEDGER);
        {
            let mut f = std::fs::File::create(&hist_path).unwrap();
            let pad = "h".repeat(380);
            let mut written = 0usize;
            let mut i = 0u64;
            while written < (3 << 20) {
                let ts = old_ts - 3600.0 + (i as f64) * 0.1;
                let line = row_line("seat-old", ts, 200, Some(&pad));
                f.write_all(line.as_bytes()).unwrap();
                written += line.len();
                i += 1;
            }
            f.flush().unwrap();
            let past = SystemTime::now() - Duration::from_secs(60);
            let _ = f.set_modified(past);
        }

        // 2. Seed a ~3 MiB active daily segment for base_now's UTC day (`proxy-usage-2026-12-19.jsonl`).
        let day_str = fleetd_infra::time::UtcTimestamp::from_unix_parts(base_now as i64, 0)
            .unwrap()
            .format_utc_seconds();
        let day_path = dir.join(format!("proxy-usage-{}.jsonl", &day_str[..10]));
        {
            let mut f = std::fs::File::create(&day_path).unwrap();
            let pad = "a".repeat(380);
            let mut written = 0usize;
            let mut i = 0u64;
            while written < (3 << 20) {
                let ts = base_now - 3000.0 + (i as f64) * 0.3;
                let line = row_line("seat-a", ts, 200, Some(&pad));
                f.write_all(line.as_bytes()).unwrap();
                written += line.len();
                i += 1;
            }
            // Add 2 recent in-window rows (1x 200, 1x 429).
            for (dt, code) in [(20.0, 200), (10.0, 429)] {
                let ts = base_now - dt;
                let line = row_line("seat-a", ts, code, None);
                f.write_all(line.as_bytes()).unwrap();
            }
            f.flush().unwrap();
            let past = SystemTime::now() - Duration::from_secs(60);
            let _ = f.set_modified(past);
        }

        let s = crate::settings::Settings::load(&dir).unwrap();
        let seats = vec!["seat-a".to_owned()];

        // Cold pass warms caches.
        let cold_r = read_many(&dir, &seats, base_now, 3);
        let cold_w = widths(&dir, &s, &seats, base_now);
        assert_eq!(cold_r["seat-a"]["requests"], json!(2));
        assert_eq!(cold_r["seat-a"]["reached"], json!(1));
        assert!(matches!(cold_w.get("seat-a"), Some(Width::Measured { errors: 1, calls: 2, .. })));

        // 6 warm passes appending 1 row (~150 B) each to the daily segment.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let mut expected_calls = 2i64;
        let mut expected_429 = 1i64;
        let mut cur_now = base_now;
        for step in 1..=6 {
            cur_now += 5.0;
            let code = if step % 2 == 0 { 429 } else { 200 };
            let line = row_line("seat-a", cur_now, code, None);
            let mut f = std::fs::OpenOptions::new().append(true).open(&day_path).unwrap();
            f.write_all(line.as_bytes()).unwrap();
            f.flush().unwrap();
            expected_calls += 1;
            if code == 429 {
                expected_429 += 1;
            }
            let r = read_many(&dir, &seats, cur_now, 3);
            let w = widths(&dir, &s, &seats, cur_now);
            assert_eq!(r["seat-a"]["requests"], json!(expected_calls), "step {step}: {r:?}");
            assert_eq!(r["seat-a"]["reached"], json!(expected_429), "step {step}: {r:?}");
            assert!(
                matches!(w.get("seat-a"), Some(Width::Measured { errors, calls, .. }) if *errors == expected_429 && *calls == expected_calls),
                "step {step} widths mismatch: {w:?}"
            );
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        eprintln!("[METRIC proxy429_scan_window_6warm] warm_rchar={warm_rchar}B");
        assert!(
            warm_rchar < 256 * 1024,
            "6 warm scan_window passes over 3 MiB historical + 3 MiB active daily segments read {warm_rchar} B; expected < 256 KiB (O(delta))"
        );

        // Fail-closed 1: appending a malformed line preserves exact unparsed count.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&day_path).unwrap();
            f.write_all(b"{not-valid-json\n").unwrap();
            f.flush().unwrap();
        }
        cur_now += 1.0;
        let r_bad = read_many(&dir, &seats, cur_now, 3);
        assert_eq!(r_bad["seat-a"]["unparsed"], json!(1), "malformed line must be counted in unparsed: {r_bad:?}");

        // Fail-closed 2: expanding window earlier (3m -> 60m) must see older rows cleanly.
        let r_wide = read_many(&dir, &seats, cur_now, 60);
        assert!(
            r_wide["seat-a"]["requests"].as_i64().unwrap_or(0) > expected_calls,
            "expanding window must include older in-day rows: {r_wide:?}"
        );

        // Fail-closed 3: truncate daily file in place (same inode, smaller len) invalidates cache.
        {
            let fresh_ts = cur_now + 10.0;
            let only = row_line("seat-a", fresh_ts, 200, None);
            std::fs::write(&day_path, only.as_bytes()).unwrap();
            cur_now = fresh_ts;
        }
        let r_trunc = read_many(&dir, &seats, cur_now, 3);
        assert_eq!(r_trunc["seat-a"]["requests"], json!(1), "truncated daily file must reset: {r_trunc:?}");
        assert_eq!(r_trunc["seat-a"]["reached"], json!(0));

        // Fail-closed 4: unlink + recreate (new inode) invalidates cache.
        std::fs::remove_file(&day_path).unwrap();
        {
            let fresh_ts = cur_now + 10.0;
            let only = row_line("seat-a", fresh_ts, 429, None);
            std::fs::write(&day_path, only.as_bytes()).unwrap();
            cur_now = fresh_ts;
        }
        let r_rot = read_many(&dir, &seats, cur_now, 3);
        assert_eq!(r_rot["seat-a"]["requests"], json!(1), "rotated daily file must reset: {r_rot:?}");
        assert_eq!(r_rot["seat-a"]["reached"], json!(1));

        // Parity: read_many_and_widths agrees with separate read_many + widths, and cache is registered in heap census.
        let (combo_r, combo_w) = read_many_and_widths(&dir, &s, &seats, cur_now, 3);
        assert_eq!(combo_r, r_rot);
        assert_eq!(combo_w, widths(&dir, &s, &seats, cur_now));
        let reg = fleetd_infra::heap::registered();
        assert!(
            reg.iter().any(|r| r.owner == "planner.proxy429.scan_window_cache"),
            "planner.proxy429.scan_window_cache must be registered in heap census"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_last_steady_rchar_is_zero_idle_o_delta_append_and_fail_closed() {
        use std::io::Write;
        use std::time::{Duration, SystemTime};

        let dir = temp_dir("file-last-rchar");
        let seats_dir = dir.join("seats");
        let noise_line = format!("[2026-12-19 10:00:00] info: {}\n", "n".repeat(450));
        let final_200 = "[2026-12-19 10:00:01] gin_logger.go:177] 200 | 1ms | 127.0.0.1 | POST \"/v1/messages\"\n";
        let final_401 = "[2026-12-19 10:00:02] gin_logger.go:177] 401 | 1ms | 127.0.0.1 | POST \"/v1/messages\"\n";

        let names = ["idle-1", "idle-2", "active-1", "active-2"];
        for name in names {
            let sdir = seats_dir.join(name);
            std::fs::create_dir_all(&sdir).unwrap();
            std::fs::write(sdir.join("config.yaml"), "port: 18080\n").unwrap();
            let log = sdir.join("proxy.log");
            let mut f = std::fs::File::create(&log).unwrap();
            let mut written = 0usize;
            // Put FINAL 200 ~1 MiB before EOF so uncached file_last has to walk ~1 MiB of noise chunks!
            f.write_all(final_200.as_bytes()).unwrap();
            written += final_200.len();
            while written < (1 << 20) {
                f.write_all(noise_line.as_bytes()).unwrap();
                written += noise_line.len();
            }
            f.flush().unwrap();
            let past = SystemTime::now() - Duration::from_secs(60);
            let _ = f.set_modified(past);
        }
        std::fs::write(dir.join("settings.json"), json!({"proxy429.journal": false, "proxy429.tail_bytes": 4_194_304}).to_string()).unwrap();
        let s = crate::settings::Settings::load(&dir).unwrap();
        let recs: Vec<(String, Option<&Value>)> = names.iter().map(|n| ((*n).to_owned(), None)).collect();
        let now = 1_800_000_000.0;

        // Cold pass populates cache.
        let cold = last_answers(&dir, &s, &recs, now);
        for name in names {
            assert_eq!(cold.get(name), Some(&Last::Answer(Some(200))), "cold {name}: {cold:?}");
        }

        // 6 warm passes: idle logs untouched, active-1 appends noise (FINAL 200 still in window), active-2 appends FINAL 401 on step 4.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for step in 1..=6 {
            {
                let mut f = std::fs::OpenOptions::new().append(true).open(seats_dir.join("active-1/proxy.log")).unwrap();
                f.write_all(noise_line.as_bytes()).unwrap();
                f.flush().unwrap();
            }
            if step == 4 {
                let mut f = std::fs::OpenOptions::new().append(true).open(seats_dir.join("active-2/proxy.log")).unwrap();
                f.write_all(final_401.as_bytes()).unwrap();
                f.flush().unwrap();
            }
            let got = last_answers(&dir, &s, &recs, now + step as f64);
            assert_eq!(got.get("idle-1"), Some(&Last::Answer(Some(200))));
            assert_eq!(got.get("idle-2"), Some(&Last::Answer(Some(200))));
            assert_eq!(got.get("active-1"), Some(&Last::Answer(Some(200))));
            let expect_a2 = if step >= 4 { Some(401) } else { Some(200) };
            assert_eq!(got.get("active-2"), Some(&Last::Answer(expect_a2)), "step {step}: {got:?}");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        eprintln!("[METRIC proxy429_file_last_6warm] warm_rchar={warm_rchar}B");
        assert!(
            warm_rchar < 128 * 1024,
            "6 warm last_answers passes over 4x 1 MiB proxy.logs read {warm_rchar} B; expected < 128 KiB"
        );

        // Fail-closed 1: truncate active-2 to only noise -> Answer(None).
        std::fs::write(seats_dir.join("active-2/proxy.log"), noise_line.as_bytes()).unwrap();
        let after_trunc = last_answers(&dir, &s, &recs, now + 20.0);
        assert_eq!(after_trunc.get("active-2"), Some(&Last::Answer(None)), "truncated log must drop old FINAL");

        // Fail-closed 2: unlink + recreate idle-1 with FINAL 401 -> Answer(Some(401)).
        let idle1 = seats_dir.join("idle-1/proxy.log");
        std::fs::remove_file(&idle1).unwrap();
        std::fs::write(&idle1, final_401.as_bytes()).unwrap();
        let after_rot = last_answers(&dir, &s, &recs, now + 25.0);
        assert_eq!(after_rot.get("idle-1"), Some(&Last::Answer(Some(401))), "rotated log must read new FINAL");

        // Fail-closed 3: replace idle-2 with symlink -> Last::Unread.
        let secret = dir.join("secret.log");
        std::fs::write(&secret, final_401.as_bytes()).unwrap();
        let idle2 = seats_dir.join("idle-2/proxy.log");
        std::fs::remove_file(&idle2).unwrap();
        std::os::unix::fs::symlink(&secret, &idle2).unwrap();
        let after_sym = last_answers(&dir, &s, &recs, now + 30.0);
        assert!(matches!(after_sym.get("idle-2"), Some(Last::Unread(_))), "symlink must fail closed: {after_sym:?}");

        let reg = fleetd_infra::heap::registered();
        assert!(
            reg.iter().any(|r| r.owner == "planner.proxy429.file_last_cache"),
            "planner.proxy429.file_last_cache must be registered in heap census"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_window_large_append_delta_falls_back_to_streaming_reader() {
        use std::io::Write;

        let dir = temp_dir("scan-window-large-delta");
        let base_now = 1_797_681_600.0;
        let day_str = fleetd_infra::time::UtcTimestamp::from_unix_parts(base_now as i64, 0)
            .unwrap()
            .format_utc_seconds();
        let day_path = dir.join(format!("proxy-usage-{}.jsonl", &day_str[..10]));
        let row_line = |ts: f64, code: i64, pad: Option<&str>| -> String {
            let mut obj = serde_json::Map::new();
            obj.insert("v".into(), json!(1));
            obj.insert("kind".into(), json!("request"));
            obj.insert("seat".into(), json!("seat-big"));
            obj.insert("ts".into(), json!(ts));
            obj.insert("at".into(), json!(ts));
            if let Some(p) = pad {
                obj.insert("pad".into(), json!(p));
            }
            obj.insert("fail".into(), json!({"status_code": code}));
            format!("{}\n", Value::Object(obj))
        };

        // 1. Seed initial daily segment and prime SCAN_WINDOW_CACHE.
        {
            let mut f = std::fs::File::create(&day_path).unwrap();
            f.write_all(row_line(base_now - 20.0, 200, None).as_bytes()).unwrap();
            f.write_all(row_line(base_now - 10.0, 429, None).as_bytes()).unwrap();
            f.flush().unwrap();
        }
        let s = crate::settings::Settings::load(&dir).unwrap();
        let seats = vec!["seat-big".to_owned()];
        let cold = read_many(&dir, &seats, base_now, 3);
        assert_eq!(cold["seat-big"]["requests"], json!(2));
        assert_eq!(cold["seat-big"]["reached"], json!(1));

        // 2. Append a single burst strictly larger than SCAN_CACHE_MAX_BYTES (8 MiB) so the
        // incremental patch path declines the allocation and falls back to streaming BufReader.
        let pad = "p".repeat(4000);
        let target_delta = SCAN_CACHE_MAX_BYTES + (512 << 10);
        let mut appended_bytes = 0usize;
        let mut burst_calls = 0i64;
        let mut burst_429 = 0i64;
        let mut cur_now = base_now;
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&day_path).unwrap();
            while appended_bytes < target_delta {
                cur_now += 0.01;
                let code = if burst_calls % 5 == 0 { 429 } else { 200 };
                let line = row_line(cur_now, code, Some(&pad));
                f.write_all(line.as_bytes()).unwrap();
                appended_bytes += line.len();
                burst_calls += 1;
                if code == 429 {
                    burst_429 += 1;
                }
            }
            f.flush().unwrap();
        }
        assert!(appended_bytes > SCAN_CACHE_MAX_BYTES);

        let after_burst = read_many(&dir, &seats, cur_now, 3);
        let expected_calls = 2 + burst_calls;
        let expected_429 = 1 + burst_429;
        assert_eq!(
            after_burst["seat-big"]["requests"],
            json!(expected_calls),
            "large append delta fallback must count every appended row: {after_burst:?}"
        );
        assert_eq!(
            after_burst["seat-big"]["reached"],
            json!(expected_429),
            "large append delta fallback must count every appended 429: {after_burst:?}"
        );
        let after_w = widths(&dir, &s, &seats, cur_now);
        assert!(
            matches!(
                after_w.get("seat-big"),
                Some(Width::Measured { errors, calls, .. }) if *errors == expected_429 && *calls == expected_calls
            ),
            "widths after large append delta mismatch: {after_w:?}"
        );

        // 3. Subsequent small append after the streaming fallback must stay accurate (no stale cache).
        cur_now += 1.0;
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&day_path).unwrap();
            f.write_all(row_line(cur_now, 429, None).as_bytes()).unwrap();
            f.flush().unwrap();
        }
        let after_tail = read_many(&dir, &seats, cur_now, 3);
        assert_eq!(after_tail["seat-big"]["requests"], json!(expected_calls + 1));
        assert_eq!(after_tail["seat-big"]["reached"], json!(expected_429 + 1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: capacity-probe (30-min window) misses SCAN_WINDOW_CACHE after capacity-board (3-min window)
    /// on stale multi-GB legacy proxy-usage.jsonl, re-bisecting the legacy file on every pass.
    #[cfg(target_os = "linux")]
    #[test]
    fn settled_stale_legacy_ledger_hits_cache_across_wider_window() {
        use std::io::Write;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-proxy429-stale-legacy-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let now = 1_760_000_000.0;
        let legacy = dir.join(LEDGER);
        let pad = "p".repeat(1500);
        {
            let mut f = std::fs::File::create(&legacy).unwrap();
            for i in 0..2500u32 {
                let ts = now - 86_400.0 + (i as f64) * 10.0;
                let line = format!(
                    "{}\n",
                    json!({"kind": "request", "seat": "old-seat", "at": ts, "pad": &pad})
                );
                f.write_all(line.as_bytes()).unwrap();
            }
            f.flush().unwrap();
        }
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        // 3-min window (capacity-board) warms cache on the stale 4 MiB legacy file.
        let r3 = refusals(&dir, now, 3).unwrap();
        assert!(r3.is_empty());

        // 30-min window (capacity-probe) must hit cache with ~0 B read because newest row in legacy is > 10h old.
        let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let r30 = refusals(&dir, now, 30).unwrap();
            assert!(r30.is_empty());
        }
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
        assert!(
            d < 32 * 1024,
            "5 wider-window (30m) calls over settled stale legacy proxy-usage.jsonl must hit cache (< 32 KiB, got {d} B)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
