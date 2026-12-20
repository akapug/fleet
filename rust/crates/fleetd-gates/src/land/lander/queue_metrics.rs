//! Duty 4's observed shell-queue activity, not an admission signal.
//!
//! Visible depth is a directory sample, not pending work at a single instant. Rolling 1h/6h/24h
//! counts join visible tickets with the terminal rows the shell managed to append. The shell may
//! remove a ticket without a row, and its rows date settlement rather than ref updates. Even a
//! complete file does not establish complete queue history (scripts/land: cleanup, answer).

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::Bones;
use fleetd_infra::heap::HeapSize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

pub const DEFAULT_MAX_RUNS_BYTES: u64 = 16 * 1024 * 1024;
pub const PROJECTION: &str = "land-queue";
const MAX_TICKET_BYTES: u64 = 64 * 1024;
const MAX_TICKETS: usize = 4096;
const WINDOWS_H: [u32; 3] = [1, 6, 24];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coverage {
    Unavailable,
    Partial,
}

impl Coverage {
    fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Partial => "partial",
        }
    }
}

#[derive(Debug, Default)]
struct Counts {
    arrivals: u64,
    terminal: u64,
    pushed: u64,
    already: u64,
    red: u64,
    conflict: u64,
    error: u64,
    moved: u64,
}

impl Counts {
    fn observe_terminal(&mut self, outcome: Terminal) {
        self.terminal += 1;
        *match outcome {
            Terminal::Pushed => &mut self.pushed,
            Terminal::Already => &mut self.already,
            Terminal::Red => &mut self.red,
            Terminal::Conflict => &mut self.conflict,
            Terminal::Error => &mut self.error,
            Terminal::Moved => &mut self.moved,
        } += 1;
    }

    fn net_per_h(&self, h: f64, available: bool) -> Option<f64> {
        available.then(|| (self.terminal as f64 - self.arrivals as f64) / h)
    }

    fn json(&self, h: f64, net_available: bool) -> Value {
        json!({
            "observed_arrivals": self.arrivals, "observed_terminal": self.terminal,
            "pushed": self.pushed, "already": self.already, "red": self.red,
            "conflict": self.conflict, "error": self.error, "moved": self.moved,
            "observed_arrivals_per_h": self.arrivals as f64 / h,
            "observed_terminal_per_h": self.terminal as f64 / h,
            "observed_pushed_tickets_per_h": self.pushed as f64 / h,
            "observed_net_per_h": self.net_per_h(h, net_available),
            "observed_red_fraction": (self.terminal > 0).then(|| self.red as f64 / self.terminal as f64),
        })
    }

    fn text(&self, h: f64, net_available: bool) -> String {
        let net = self
            .net_per_h(h, net_available)
            .map_or_else(|| "unavailable".into(), |n| format!("{n:+.2}/h"));
        format!(
            "observed_arrivals={} ({:.2}/h) observed_terminal={} ({:.2}/h) observed_net={net} pushed_tickets={} already={} red={} conflict={} error={} moved={}",
            self.arrivals, self.arrivals as f64 / h, self.terminal, self.terminal as f64 / h,
            self.pushed, self.already, self.red, self.conflict, self.error, self.moved,
        )
    }
}

#[derive(Debug)]
struct WindowMetrics {
    hours: u32,
    counts: Counts,
    seats: BTreeMap<String, Counts>,
}

#[derive(Debug)]
pub struct QueueMetrics {
    now_s: f64,
    queue_dir: PathBuf,
    visible_depth: Option<u64>,
    visible_p0_depth: Option<u64>,
    pub pregate_green: u64,
    pub pregate_green_oldest_s: Option<f64>,
    /// `pregate_green` over the waiting population alone (stale-on-main tickets excluded), for the stack's
    /// "lanes qualified, not pushed" count.
    waiting_pregate_green: u64,
    oldest_visible_ticket_age_s: Option<f64>,
    visible_age_unknown: u64,
    corrupt_lines: u64,
    duplicate_rows: u64,
    ambiguous_tickets: u64,
    incomplete_final_line: bool,
    truncated: bool,
    coverage: Coverage,
    windows: Vec<WindowMetrics>,
    /// The most recent pushed terminal answer's time in the readable history, None when it names none.
    last_pushed_s: Option<f64>,
    // Share the bounded parsed history with the stack fold. No second read or per-ticket reparse.
    runs: Arc<ParsedRuns>,
    /// The tickets actually waiting: the visible files minus the ones whose `tip` the land repo's main already holds.
    /// Equal to `visible_depth` when no repo was read or git did not answer — the reading then fails toward alarming.
    waiting_depth: Option<u64>,
    /// The oldest waiting ticket's age, the `oldest_visible_ticket_age_s` rule over the waiting population alone.
    oldest_wait_s: Option<f64>,
    /// Visible tickets whose tip is an ancestor of the land repo's main: stale, not waiting.
    stale_on_main: u64,
    /// Visible tickets whose on-main status could not be read (no `tip` line, a tip that is no object id, or no
    /// readable main): they count as waiting, and the count is surfaced so the reading stays honest.
    on_main_unknown: u64,
    /// The land repo main ref's head commit time (%ct) when git answered, the second half of "since last land":
    /// a break-glass push moves main without writing a RESULT `pushed` row.
    main_head_s: Option<f64>,
    /// The ref `main_head_s` and the stale check read (`refs/remotes/origin/main` only).
    main_ref: Option<String>,
    /// The ancestor set hit `MAIN_HISTORY_MAX`: a tip older than the cut reads not-on-main, which fails toward
    /// alarming; the source says the history was cut.
    main_history_truncated: bool,
    /// Why the named repo's main did not read, when one was named; None when no repo was asked or git answered.
    git_error: Option<String>,
    /// The last red terminal answers, newest first, at most 3: time, seat and the answer's detail.
    red_rows: Vec<(f64, String, String)>,
    pushed_24h_p50_min: Option<f64>,
    pushed_24h_known: u64,
    pushed_24h_total: u64,
}

impl QueueMetrics {
    fn net_available(&self) -> bool {
        self.coverage == Coverage::Partial && self.visible_depth.is_some()
    }
}

pub fn resolve_queue_dir() -> PathBuf {
    // No HOME at all reads as the current directory, the same fallback as before.
    let env = |k: &str| {
        let v = std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
        if k == "HOME" { v.filter(|s| !s.is_empty()).or_else(|| Some(".".to_owned())) } else { v }
    };
    resolve_queue_dir_in(&env).unwrap_or_else(|| PathBuf::from("."))
}

/// The land queue dir the environment `env` names: LAND_QUEUE_DIR, else the queue's dir under XDG_STATE_HOME, else
/// under `$HOME/.local/state`; None when it names none of the three (a reader with a host seam, the fab alarm, asks
/// here so a fixture's environment decides and the process's never does).
pub fn resolve_queue_dir_in(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let named = |k: &str| env(k).filter(|v| !v.is_empty());
    if let Some(dir) = named("LAND_QUEUE_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = named("XDG_STATE_HOME") {
        return Some(PathBuf::from(xdg).join("current-land"));
    }
    named("HOME").map(|home| PathBuf::from(home).join(".local/state/current-land"))
}

fn check_dir_no_symlink(path: &Path, label: &str) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{label} {}: {e}", path.display())),
        Ok(m) if m.file_type().is_symlink() => {
            Err(format!("{label} {} is a symlink", path.display()))
        }
        Ok(m) if !m.is_dir() => Err(format!("{label} {} is not a directory", path.display())),
        Ok(_) => Ok(true),
    }
}

fn ns_prefix_to_s(ticket_id: &str) -> Option<f64> {
    let head = ticket_id.split('-').next()?;
    let ns: u64 = head.parse().ok()?;
    (ns >= 1_000_000_000_000_000_000).then_some((ns as f64) / 1e9)
}

/// A land row's `ts`, the UTC RFC 3339 stamp scripts/land writes (`YYYY-MM-DDTHH:MM:SS[.fraction]Z`), as epoch
/// seconds: fleetd_infra::time's reader with the `Z` (either case) required, never an offset, and no instant before 1970.
fn parse_rfc3339_utc(s: &str) -> Option<f64> {
    s.ends_with(['Z', 'z'])
        .then(|| fleetd_infra::time::UtcTimestamp::parse_rfc3339(s))
        .flatten()
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .filter(|t| *t >= 0.0)
}

fn parse_ts(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return (n.is_finite() && n >= 0.0).then_some(n);
    }
    v.as_str().and_then(parse_rfc3339_utc)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Terminal {
    Pushed,
    Already,
    Red,
    Conflict,
    Error,
    Moved,
}

impl Terminal {
    fn parse(outcome: &str) -> Option<Self> {
        Some(match outcome {
            "pushed" => Self::Pushed,
            "already" => Self::Already,
            "red" => Self::Red,
            "conflict" => Self::Conflict,
            "error" => Self::Error,
            "moved" => Self::Moved,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct RunRow {
    ts_s: f64,
    seat: String,
    outcome: Terminal,
    door_wait_s: Option<f64>,
    arrival_s: Option<f64>,
    early_conflict: bool,
    pushed_sha: Option<String>,
    /// The answer's detail, cut to this many bytes: a red's carries the tests it names.
    detail: String,
}

impl HeapSize for RunRow {
    fn heap_bytes(&self) -> usize {
        self.seat.heap_bytes().saturating_add(self.detail.heap_bytes()).saturating_add(self.pushed_sha.heap_bytes())
    }
}

/// The most detail bytes one row carries into the stall reading.
const DETAIL_BYTES: usize = 2048;

fn normalize_seat(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

fn arrival_time(at: f64) -> Option<f64> {
    (at.is_finite() && at > 0.0).then_some(at)
}

fn parse_run(raw_line: &[u8]) -> Option<(String, RunRow)> {
    let val: Value = serde_json::from_slice(raw_line).ok()?;
    let id = val.get("ticket")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let ts_s = parse_ts(val.get("ts")?)?;
    let outcome = Terminal::parse(val.get("outcome")?.as_str()?)?;
    let early_conflict = match val.get("early_conflict") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    if early_conflict && outcome != Terminal::Conflict {
        return None;
    }
    // The shell's wait is from enqueued_ns, whereas the ID is minted before queue setup.
    // Both are estimates here: ts has only whole-second precision and wait can be defaulted.
    let door_wait_s = val
        .get("door_wait_s")
        .and_then(Value::as_f64)
        .filter(|w| w.is_finite() && *w >= 0.0);
    let arrival_s = door_wait_s
        .and_then(|w| arrival_time(ts_s - w))
        .or_else(|| ns_prefix_to_s(id).filter(|at| *at <= ts_s));
    let seat = normalize_seat(val.get("seat").and_then(Value::as_str));
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(DETAIL_BYTES)
        .collect();
    Some((
        id.to_owned(),
        RunRow {
            ts_s,
            seat,
            outcome,
            door_wait_s,
            arrival_s,
            early_conflict,
            pushed_sha: match (&outcome, val["pushed"]["ref"].as_str()) {
                (Terminal::Pushed, Some("refs/heads/main")) => val["pushed"]["sha"].as_str()
                    .filter(|sha| crate::land::git::is_oid(sha)).map(str::to_owned),
                _ => None,
            },
            detail,
        },
    ))
}

// Pass one lookbehind byte to the shared bounded reader so an aligned cap does not discard
// a whole row. The extra byte is never given to the line parser.
fn runs_tail_range(bytes: &[u8], max: u64, cut: bool) -> (usize, usize, bool, bool) {
    let truncated = cut || bytes.len() as u64 > max;
    let (tail_start, aligned) = if bytes.len() as u64 > max {
        (1usize, bytes[0] == b'\n')
    } else {
        (0usize, !cut)
    };
    let tail = &bytes[tail_start..];
    let incomplete_final_line = !tail.is_empty() && !tail.ends_with(b"\n");
    let end_rel = if incomplete_final_line {
        tail.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
    } else {
        tail.len()
    };
    let start_rel = if aligned {
        0
    } else {
        tail[..end_rel]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(end_rel, |i| i + 1)
    };
    (tail_start + start_rel, tail_start + end_rel, truncated, incomplete_final_line)
}

fn runs_tail(bytes: &[u8], max: u64, cut: bool) -> (&[u8], bool, bool) {
    let (start, end, truncated, incomplete_final_line) = runs_tail_range(bytes, max, cut);
    (&bytes[start..end], truncated, incomplete_final_line)
}

/// Strict check for a live `scripts/land` `pregate green ... base=<hex> gate=<id>` stamp:
/// reuses `door::shadow::parse_pregate_value` and fails closed on `red`, `conflict`,
/// missing or non-hex `base=`, missing `gate=`, or malformed lines.
fn is_pregate_green(raw: &str) -> bool {
    let Some(stamp) = crate::land::door::shadow::parse_pregate_value(raw) else {
        return false;
    };
    let is_green_word = stamp.word.split_whitespace().next() == Some("green");
    let has_hex_base = stamp
        .base
        .as_deref()
        .is_some_and(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_hexdigit()));
    let has_gate = stamp.gate.as_deref().is_some_and(|g| !g.is_empty());
    is_green_word && has_hex_base && has_gate
}

/// Maximum `land_runs.jsonl` paths held in the incremental parsed-row LRU cache.
const RUNS_CACHE_CAP: usize = 16;
/// Trailing byte fingerprint verified before applying an incremental append delta.
const RUNS_TAIL_PROBE_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RunsStamp {
    dev: u64,
    ino: u64,
    file_len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl RunsStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            file_len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ParsedRuns {
    rows: HashMap<String, Option<RunRow>>,
    valid_rows: usize,
    corrupt_lines: u64,
    duplicate_rows: u64,
    ambiguous_tickets: u64,
    incomplete_final_line: bool,
    truncated: bool,
    file_empty: bool,
    runs_present: bool,
}

impl HeapSize for ParsedRuns {
    fn heap_bytes(&self) -> usize {
        self.rows.heap_bytes()
    }
}

impl ParsedRuns {
    fn missing() -> Self {
        Self::default()
    }

    fn coverage(&self) -> Coverage {
        if self.runs_present && ((!self.truncated && self.file_empty) || self.valid_rows > 0) {
            Coverage::Partial
        } else {
            Coverage::Unavailable
        }
    }

    fn fold_complete_lines(&mut self, complete: &[u8]) {
        for raw_line in complete.split(|&b| b == b'\n') {
            if raw_line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Some((id, row)) = parse_run(raw_line) else {
                self.corrupt_lines += 1;
                continue;
            };
            match self.rows.entry(id) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(Some(row));
                    self.valid_rows += 1;
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    self.duplicate_rows += 1;
                    if e.get().as_ref().is_some_and(|prior| prior != &row) {
                        self.ambiguous_tickets += 1;
                        self.valid_rows = self.valid_rows.saturating_sub(1);
                        e.insert(None); // Never pick a winner for contradictory terminal observations.
                    }
                }
            }
        }
    }
}

struct RunsCacheEntry {
    stamp: RunsStamp,
    offset: u64,
    tail_probe: Vec<u8>,
    max_bytes: u64,
    parsed: Arc<ParsedRuns>,
}

impl HeapSize for RunsCacheEntry {
    fn heap_bytes(&self) -> usize {
        self.tail_probe
            .heap_bytes()
            .saturating_add(self.parsed.heap_bytes())
    }
}

#[derive(Default)]
struct RunsCache {
    entries: Vec<(PathBuf, RunsCacheEntry)>,
}

impl RunsCache {
    fn evict(&mut self, path: &Path) {
        self.entries.retain(|(p, _)| p != path);
    }

    fn put(&mut self, path: PathBuf, entry: RunsCacheEntry) {
        self.entries.retain(|(p, _)| p != &path);
        while self.entries.len() >= RUNS_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((path, entry));
    }
}

static RUNS_CACHE: OnceLock<Mutex<RunsCache>> = OnceLock::new();

fn runs_cache() -> &'static Mutex<RunsCache> {
    RUNS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![runs_cache_census()]));
        Mutex::new(RunsCache::default())
    })
}

fn runs_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "gates.land.queue_metrics_runs",
        "land/lander/queue_metrics.rs:RUNS_CACHE",
        "RUNS_CACHE_CAP",
    )
    .bound(RUNS_CACHE_CAP);
    let Some(cache) = RUNS_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.of(st.entries.len(), &st.entries))
}

fn evict_runs_cache(path: &Path) {
    if let Some(cache) = RUNS_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).evict(path);
    }
}

struct AppendCandidate {
    stamp: RunsStamp,
    offset: u64,
    tail_probe: Vec<u8>,
    parsed: Arc<ParsedRuns>,
}

fn read_verified_runs_delta(
    path: &Path,
    prev: &AppendCandidate,
    max_runs_bytes: u64,
) -> io::Result<Option<(RunsStamp, Vec<u8>)>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    let fmeta = fh.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if fmeta.dev() != prev.stamp.dev
        || fmeta.ino() != prev.stamp.ino
        || fmeta.len() <= prev.offset
        || fmeta.len() > max_runs_bytes
    {
        return Ok(None);
    }
    let probe_len = prev.tail_probe.len();
    let Some(read_start) = prev.offset.checked_sub(probe_len as u64) else {
        return Ok(None);
    };
    let delta_total = fmeta.len().saturating_sub(read_start);
    let Ok(need) = usize::try_from(delta_total) else {
        return Ok(None);
    };
    fh.seek(SeekFrom::Start(read_start))?;
    let mut buf = Vec::with_capacity(need);
    (&mut fh).take(delta_total).read_to_end(&mut buf)?;
    if buf.len() != need || buf[..probe_len] != prev.tail_probe[..] {
        return Ok(None);
    }
    Ok(Some((RunsStamp::from_meta(&fmeta), buf)))
}

fn load_runs(runs_path: &Path, max_runs_bytes: u64) -> Result<Arc<ParsedRuns>, String> {
    let pre_stamp = match std::fs::symlink_metadata(runs_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_runs_cache(runs_path);
            return Ok(Arc::new(ParsedRuns::missing()));
        }
        Err(e) => {
            evict_runs_cache(runs_path);
            return Err(format!("read {}: {e}", runs_path.display()));
        }
        Ok(m) if m.file_type().is_file() => Some(RunsStamp::from_meta(&m)),
        Ok(_) => {
            evict_runs_cache(runs_path);
            None
        }
    };

    if let Some(stamp) = pre_stamp {
        let candidate = {
            let mut cache = runs_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cache.entries.iter().position(|(p, _)| p == runs_path) {
                let entry = &cache.entries[pos].1;
                if entry.stamp == stamp && entry.max_bytes == max_runs_bytes {
                    let hit = Arc::clone(&entry.parsed);
                    if pos + 1 < cache.entries.len() {
                        let moved = cache.entries.remove(pos);
                        cache.entries.push(moved);
                    }
                    return Ok(hit);
                }
                if !entry.parsed.truncated
                    && entry.max_bytes == max_runs_bytes
                    && entry.stamp.dev == stamp.dev
                    && entry.stamp.ino == stamp.ino
                    && stamp.file_len > entry.offset
                    && stamp.file_len <= max_runs_bytes
                {
                    Some(AppendCandidate {
                        stamp: entry.stamp,
                        offset: entry.offset,
                        tail_probe: entry.tail_probe.clone(),
                        parsed: Arc::clone(&entry.parsed),
                    })
                } else {
                    cache.entries.remove(pos);
                    None
                }
            } else {
                None
            }
        };

        if let Some(prev) = candidate {
            match read_verified_runs_delta(runs_path, &prev, max_runs_bytes) {
                Ok(Some((after_stamp, buf))) => {
                    let probe_len = prev.tail_probe.len();
                    let appended = &buf[probe_len..];
                    let incomplete_final_line = !appended.is_empty() && !appended.ends_with(b"\n");
                    let complete_len = appended
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map_or(0, |i| i + 1);
                    let mut next = (*prev.parsed).clone();
                    if complete_len > 0 {
                        next.fold_complete_lines(&appended[..complete_len]);
                    }
                    next.incomplete_final_line = incomplete_final_line;
                    next.truncated = false;
                    next.file_empty = after_stamp.file_len == 0;
                    next.runs_present = true;
                    let (new_offset, new_probe) = if complete_len > 0 {
                        let consumed = probe_len + complete_len;
                        let keep = RUNS_TAIL_PROBE_BYTES.min(consumed);
                        (
                            prev.offset + complete_len as u64,
                            buf[consumed - keep..consumed].to_vec(),
                        )
                    } else {
                        (prev.offset, prev.tail_probe)
                    };
                    let parsed = Arc::new(next);
                    if std::fs::symlink_metadata(runs_path).is_ok_and(|post| {
                        post.file_type().is_file() && RunsStamp::from_meta(&post) == after_stamp
                    }) {
                        let mut cache = runs_cache().lock().unwrap_or_else(|e| e.into_inner());
                        cache.put(
                            runs_path.to_path_buf(),
                            RunsCacheEntry {
                                stamp: after_stamp,
                                offset: new_offset,
                                tail_probe: new_probe,
                                max_bytes: max_runs_bytes,
                                parsed: Arc::clone(&parsed),
                            },
                        );
                    }
                    return Ok(parsed);
                }
                Ok(None) => {
                    let mut cache = runs_cache().lock().unwrap_or_else(|e| e.into_inner());
                    cache
                        .entries
                        .retain(|(p, e)| p != runs_path || e.stamp != prev.stamp);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    evict_runs_cache(runs_path);
                    return Ok(Arc::new(ParsedRuns::missing()));
                }
                Err(e) => {
                    evict_runs_cache(runs_path);
                    return Err(format!("read {}: {e}", runs_path.display()));
                }
            }
        }
    }

    let (bytes, cut, fmeta) = match fleetd_infra::fs::read_no_follow_meta(
        runs_path,
        max_runs_bytes.saturating_add(1),
        true,
    ) {
        Ok(got) => got,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            evict_runs_cache(runs_path);
            return Ok(Arc::new(ParsedRuns::missing()));
        }
        Err(e) => {
            evict_runs_cache(runs_path);
            return Err(format!("read {}: {e}", runs_path.display()));
        }
    };
    let (complete, truncated, incomplete_final_line) = runs_tail(&bytes, max_runs_bytes, cut);
    let mut parsed = ParsedRuns {
        runs_present: true,
        truncated,
        incomplete_final_line,
        file_empty: bytes.is_empty(),
        ..ParsedRuns::default()
    };
    parsed.fold_complete_lines(complete);
    let parsed = Arc::new(parsed);
    if fmeta.is_file() {
        let after_stamp = RunsStamp::from_meta(&fmeta);
        let size_consistent = truncated || bytes.len() as u64 == after_stamp.file_len;
        if size_consistent
            && std::fs::symlink_metadata(runs_path).is_ok_and(|post| {
                post.file_type().is_file() && RunsStamp::from_meta(&post) == after_stamp
            })
        {
            let (offset, tail_probe) = if !truncated {
                let keep = RUNS_TAIL_PROBE_BYTES.min(complete.len());
                (
                    complete.len() as u64,
                    complete[complete.len() - keep..].to_vec(),
                )
            } else {
                (0, Vec::new())
            };
            let mut cache = runs_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.put(
                runs_path.to_path_buf(),
                RunsCacheEntry {
                    stamp: after_stamp,
                    offset,
                    tail_probe,
                    max_bytes: max_runs_bytes,
                    parsed: Arc::clone(&parsed),
                },
            );
        }
    }
    Ok(parsed)
}

/// The most main-history commits one stale check keeps, newest first (`git rev-list --max-count`): past it a tip
/// reads not-on-main, which fails toward alarming, and the reading's source says the history was cut.
const MAIN_HISTORY_MAX: usize = 100_000;
/// One git call's wall bound inside a metrics collect (log and rev-list over a local checkout are milliseconds).
const GIT_BOUND: Duration = Duration::from_secs(10);
/// Ref consulted for main head time and stale-ticket ancestry (`refs/remotes/origin/main` only).
const MAIN_REF: &str = "refs/remotes/origin/main";
/// Maximum repositories held in the `(repo, main_oid)` main-head/ancestor LRU cache.
const MAIN_CACHE_CAP: usize = 8;

#[cfg(test)]
thread_local! {
    static TEST_GIT_LOG_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_GIT_REVLIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct MainAncestors {
    on_main: HashSet<String>,
    history_truncated: bool,
}

impl HeapSize for MainAncestors {
    fn heap_bytes(&self) -> usize {
        self.on_main.heap_bytes()
    }
}

/// What one repo's main reads for the stale-ticket and last-land cures: the ref that verified, its head commit's
/// committer time, and (when visible tickets actually carry OID tips) the cached set of commits its history holds,
/// so a ticket whose `tip` main already contains is stale, not waiting.
struct MainRead {
    git_ref: &'static str,
    head_s: f64,
    ancestors: Option<Arc<MainAncestors>>,
}

struct MainCacheEntry {
    main_oid: String,
    head_s: f64,
    ancestors: Option<Arc<MainAncestors>>,
}

impl HeapSize for MainCacheEntry {
    fn heap_bytes(&self) -> usize {
        self.main_oid
            .heap_bytes()
            .saturating_add(self.ancestors.heap_bytes())
    }
}

#[derive(Default)]
struct MainCache {
    entries: Vec<(PathBuf, MainCacheEntry)>,
}

impl MainCache {
    fn evict(&mut self, repo_key: &Path) {
        self.entries.retain(|(k, _)| k != repo_key);
    }

    fn get_matching(&mut self, repo_key: &Path, oid: &str) -> Option<(f64, Option<Arc<MainAncestors>>)> {
        let pos = self.entries.iter().position(|(k, _)| k == repo_key)?;
        if self.entries[pos].1.main_oid != oid {
            return None;
        }
        let ans = (
            self.entries[pos].1.head_s,
            self.entries[pos].1.ancestors.clone(),
        );
        if pos + 1 < self.entries.len() {
            let moved = self.entries.remove(pos);
            self.entries.push(moved);
        }
        Some(ans)
    }

    fn put(
        &mut self,
        repo_key: PathBuf,
        main_oid: String,
        head_s: f64,
        ancestors: Option<Arc<MainAncestors>>,
    ) {
        let merged = if let Some(pos) = self.entries.iter().position(|(k, _)| k == &repo_key) {
            let prev = self.entries.remove(pos).1;
            if prev.main_oid == main_oid {
                ancestors.or(prev.ancestors)
            } else {
                ancestors
            }
        } else {
            ancestors
        };
        while self.entries.len() >= MAIN_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((
            repo_key,
            MainCacheEntry {
                main_oid,
                head_s,
                ancestors: merged,
            },
        ));
    }
}

static MAIN_CACHE: OnceLock<Mutex<MainCache>> = OnceLock::new();

fn main_cache() -> &'static Mutex<MainCache> {
    MAIN_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![main_cache_census()]));
        Mutex::new(MainCache::default())
    })
}

fn main_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "gates.land.queue_metrics_main",
        "land/lander/queue_metrics.rs:MAIN_CACHE",
        "MAIN_CACHE_CAP",
    )
    .bound(MAIN_CACHE_CAP);
    let Some(cache) = MAIN_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.of(st.entries.len(), &st.entries))
}

fn main_repo_key(repo: &Path) -> PathBuf {
    fleetd_infra::revlist_cache::gitdirs_no_spawn(repo)
        .map(|(_, common)| common)
        .unwrap_or_else(|| std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf()))
}

fn fetch_main_head_s(repo: &Path, rev: &str) -> Result<f64, String> {
    #[cfg(test)]
    TEST_GIT_LOG_CALLS.with(|c| c.set(c.get() + 1));
    let head = crate::land::git::run(repo, &["log", "-1", "--format=%ct", rev], GIT_BOUND, &[]);
    if head.code == 0 {
        if let Ok(head_s) = head.out.trim().parse::<f64>() {
            if head_s.is_finite() && head_s >= 0.0 {
                return Ok(head_s);
            }
        }
    }
    Err(format!("no main ref reads ({MAIN_REF})"))
}

fn fetch_main_ancestors(repo: &Path, rev: &str) -> Result<Arc<MainAncestors>, String> {
    #[cfg(test)]
    TEST_GIT_REVLIST_CALLS.with(|c| c.set(c.get() + 1));
    let max = MAIN_HISTORY_MAX.to_string();
    let revs = crate::land::git::run(
        repo,
        &["rev-list", &format!("--max-count={max}"), rev],
        GIT_BOUND,
        &[],
    );
    if revs.code != 0 {
        return Err(format!(
            "git rev-list {MAIN_REF}: {}",
            crate::land::git::said(revs.code, &revs.out, &revs.err, 200)
        ));
    }
    let on_main: HashSet<String> = revs.out.lines().map(|l| l.trim().to_owned()).collect();
    let history_truncated = on_main.len() >= MAIN_HISTORY_MAX;
    Ok(Arc::new(MainAncestors {
        on_main,
        history_truncated,
    }))
}

/// `refs/remotes/origin/main` only: what the land driver pushes and the follower fetches. A local `refs/heads/main`
/// can run ahead of what was pushed, so falling back to it would read an unpushed commit as a pushed land. Resolves
/// `refs/remotes/origin/main` without spawning git via `fleetd_infra::revlist_cache`, memoizes `(head_s,
/// ancestors)` per `(repo, main_oid)`, and only runs `git rev-list` when `need_ancestors` is true.
fn read_main_for(repo: &Path, need_ancestors: bool) -> Result<MainRead, String> {
    let Some(oid) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, MAIN_REF) else {
        if let Some(cache) = MAIN_CACHE.get() {
            let key = main_repo_key(repo);
            cache.lock().unwrap_or_else(|e| e.into_inner()).evict(&key);
        }
        let head_s = fetch_main_head_s(repo, MAIN_REF)?;
        let ancestors = if need_ancestors {
            Some(fetch_main_ancestors(repo, MAIN_REF)?)
        } else {
            None
        };
        return Ok(MainRead {
            git_ref: MAIN_REF,
            head_s,
            ancestors,
        });
    };

    let repo_key = main_repo_key(repo);
    let cached = {
        let mut cache = main_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.get_matching(&repo_key, &oid)
    };
    let (head_s, existing_ancestors) = match cached {
        Some((ts, Some(anc))) => {
            return Ok(MainRead {
                git_ref: MAIN_REF,
                head_s: ts,
                ancestors: need_ancestors.then_some(anc),
            });
        }
        Some((ts, None)) if !need_ancestors => {
            return Ok(MainRead {
                git_ref: MAIN_REF,
                head_s: ts,
                ancestors: None,
            });
        }
        Some((ts, None)) => (ts, None),
        None => (fetch_main_head_s(repo, &oid)?, None),
    };
    let ancestors = if need_ancestors {
        Some(match existing_ancestors {
            Some(anc) => anc,
            None => fetch_main_ancestors(repo, &oid)?,
        })
    } else {
        None
    };
    {
        let mut cache = main_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.put(repo_key, oid, head_s, ancestors.clone());
    }
    Ok(MainRead {
        git_ref: MAIN_REF,
        head_s,
        ancestors,
    })
}

#[cfg(test)]
fn read_main(repo: &Path) -> Result<MainRead, String> {
    read_main_for(repo, true)
}

struct ParsedTicket {
    name: String,
    is_p0: bool,
    enq_s: Option<f64>,
    seat: String,
    is_green: bool,
    tip: Option<String>,
}

pub fn collect_queue_metrics(
    queue_dir: &Path,
    now_s: f64,
    max_runs_bytes: u64,
) -> Result<QueueMetrics, String> {
    collect_queue_metrics_in(queue_dir, now_s, max_runs_bytes, None)
}

pub fn collect_queue_metrics_in(
    queue_dir: &Path,
    now_s: f64,
    max_runs_bytes: u64,
    repo: Option<&Path>,
) -> Result<QueueMetrics, String> {
    if !now_s.is_finite() || now_s < 0.0 {
        return Err("invalid now_s timestamp".into());
    }
    if !check_dir_no_symlink(queue_dir, "queue dir")? {
        return Err(format!("queue dir {} does not exist", queue_dir.display()));
    }
    let mut arrivals: HashMap<String, (f64, String)> = HashMap::new();
    let mut queue_depth: u64 = 0;
    let mut p0_depth: u64 = 0;
    let mut pregate_green: u64 = 0;
    let mut pregate_green_oldest_age: Option<f64> = None;
    let mut pregate_green_age_unknown: u64 = 0;
    let mut oldest_age: Option<f64> = None;
    let mut visible_age_unknown = 0;
    let tickets_dir = queue_dir.join("tickets");
    let tickets_present = check_dir_no_symlink(&tickets_dir, "tickets dir")?;
    let mut parsed_tickets: Vec<ParsedTicket> = Vec::new();
    if tickets_present {
        let mut count = 0usize;
        let rd = std::fs::read_dir(&tickets_dir)
            .map_err(|e| format!("read_dir {}: {e}", tickets_dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("tickets dir entry: {e}"))?;
            let name = entry.file_name();
            let Some(name_s) = name.to_str() else {
                return Err(format!(
                    "ticket {} has non-UTF-8 name",
                    entry.path().display()
                ));
            };
            if name_s.starts_with('.') {
                continue;
            }
            count += 1;
            if count > MAX_TICKETS {
                return Err(format!("tickets dir exceeds {MAX_TICKETS}-entry bound"));
            }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!("ticket {} is a symlink", path.display()));
            }
            if !meta.file_type().is_file() {
                return Err(format!("ticket {} is not a regular file", path.display()));
            }
            let (raw, _) = fleetd_infra::fs::read_no_follow(&path, MAX_TICKET_BYTES, false)
                .map_err(|e| format!("read ticket {}: {e}", path.display()))?;
            let text = std::str::from_utf8(&raw)
                .map_err(|_| format!("ticket {} is not UTF-8", path.display()))?;
            let (mut prio, mut enq_s, mut seat, mut last_pregate, mut tip) =
                ("normal", None::<f64>, None::<&str>, None::<&str>, None::<&str>);
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("priority ") {
                    prio = v.trim();
                } else if let Some(v) = line.strip_prefix("enqueued_ns ") {
                    if let Ok(ns) = v.trim().parse::<u64>() {
                        enq_s = Some((ns as f64) / 1e9);
                    }
                } else if let Some(v) = line.strip_prefix("seat ") {
                    seat = Some(v.trim());
                } else if let Some(v) = line.strip_prefix("pregate ") {
                    last_pregate = Some(v);
                } else if line.trim() == "pregate" {
                    last_pregate = Some("");
                } else if let Some(v) = line.strip_prefix("tip ") {
                    tip = Some(v.trim());
                }
            }
            parsed_tickets.push(ParsedTicket {
                name: name_s.to_owned(),
                is_p0: prio == "p0",
                enq_s,
                seat: normalize_seat(seat),
                is_green: last_pregate.is_some_and(is_pregate_green),
                tip: tip.map(str::to_owned),
            });
        }
    }

    // The waiting population: visible tickets minus the ones whose tip the land repo's main already holds. Git
    // unreadable or no repo named leaves every ticket waiting. Only request main's ancestor set when at least one
    // visible ticket carries a valid OID tip.
    let need_ancestors = parsed_tickets
        .iter()
        .any(|t| t.tip.as_deref().is_some_and(crate::land::git::is_oid));
    let main = repo.map(|r| read_main_for(r, need_ancestors));
    let (main_head_s, main_ref, main_history_truncated, git_error) = match &main {
        Some(Ok(m)) => (
            Some(m.head_s),
            Some(m.git_ref.to_owned()),
            m.ancestors.as_ref().is_some_and(|a| a.history_truncated),
            None,
        ),
        Some(Err(why)) => (None, None, false, Some(why.clone())),
        None => (None, None, false, None),
    };
    let mut waiting_depth: u64 = 0;
    let mut waiting_pregate_green: u64 = 0;
    let mut oldest_wait_age: Option<f64> = None;
    let mut waiting_age_unknown: u64 = 0;
    let mut stale_on_main: u64 = 0;
    let mut on_main_unknown: u64 = 0;

    for ticket in parsed_tickets {
        // On-main is Some only when a readable main's ancestor set was consulted and the tip is a full object
        // id: anything else is unknown, counted as waiting so the reading fails toward alarming.
        let on_main = match (&main, ticket.tip.as_deref()) {
            (Some(Ok(m)), Some(t)) if crate::land::git::is_oid(t) => {
                m.ancestors.as_ref().map(|a| a.on_main.contains(t))
            }
            _ => None,
        };
        let arrived = ticket.enq_s.and_then(arrival_time).filter(|at| *at <= now_s);
        queue_depth += 1;
        if ticket.is_p0 {
            p0_depth += 1;
        }
        if ticket.is_green {
            pregate_green += 1;
        }
        if on_main == Some(true) {
            stale_on_main += 1;
        } else {
            waiting_depth += 1;
            if ticket.is_green {
                waiting_pregate_green += 1;
            }
            match arrived {
                Some(t) => {
                    let age = now_s - t;
                    oldest_wait_age = Some(oldest_wait_age.map_or(age, |cur| cur.max(age)));
                }
                None => waiting_age_unknown += 1,
            }
            if on_main.is_none() {
                on_main_unknown += 1;
            }
        }
        if let Some(t) = arrived {
            let age = now_s - t;
            oldest_age = Some(oldest_age.map_or(age, |cur| cur.max(age)));
            if ticket.is_green {
                pregate_green_oldest_age =
                    Some(pregate_green_oldest_age.map_or(age, |cur| cur.max(age)));
            }
            arrivals.insert(ticket.name, (t, ticket.seat));
        } else {
            visible_age_unknown += 1;
            if ticket.is_green {
                pregate_green_age_unknown += 1;
            }
        }
    }

    let runs_path = queue_dir.join("land_runs.jsonl");
    let runs = load_runs(&runs_path, max_runs_bytes)?;
    let coverage = runs.coverage();
    let corrupt_lines = runs.corrupt_lines;
    let duplicate_rows = runs.duplicate_rows;
    let ambiguous_tickets = runs.ambiguous_tickets;
    let incomplete_final_line = runs.incomplete_final_line;
    let truncated = runs.truncated;
    let terminals: Vec<_> = runs
        .rows
        .iter()
        .filter_map(|(id, row)| {
            let row = row.as_ref()?;
            (!row.early_conflict && row.ts_s <= now_s).then_some((id, row))
        })
        .collect();
    for (id, row) in &terminals {
        // A visible timestamp wins over an estimate reconstructed from a terminal row.
        if let Some((_, seat)) = arrivals.get_mut(*id) {
            if seat == "unknown" {
                seat.clone_from(&row.seat);
            }
        } else if let Some(at) = row.arrival_s {
            arrivals.insert((*id).clone(), (at, row.seat.clone()));
        }
    }

    let mut windows = Vec::with_capacity(WINDOWS_H.len());
    let (mut pushed_24h_p50_min, mut pushed_24h_known, mut pushed_24h_total) = (None, 0u64, 0u64);
    for hours in WINDOWS_H {
        let since = now_s - f64::from(hours) * 3600.0;
        let mut counts = Counts::default();
        let mut seats: BTreeMap<String, Counts> = BTreeMap::new();
        let mut pushed_waits_min: Vec<f64> = Vec::new();
        for (at, seat) in arrivals.values() {
            if *at >= since && *at <= now_s {
                counts.arrivals += 1;
                seats.entry(seat.clone()).or_default().arrivals += 1;
            }
        }
        for (_, row) in &terminals {
            if row.ts_s >= since {
                counts.observe_terminal(row.outcome);
                seats
                    .entry(row.seat.clone())
                    .or_default()
                    .observe_terminal(row.outcome);
                if hours == 24 && row.outcome == Terminal::Pushed {
                    if let Some(w) = row.door_wait_s {
                        pushed_waits_min.push(w / 60.0);
                    }
                }
            }
        }
        if hours == 24 {
            pushed_24h_total = counts.pushed;
            pushed_24h_known = pushed_waits_min.len() as u64;
            pushed_24h_p50_min = fleetd_bones::land_passes::pct(&pushed_waits_min, 0.5);
        }
        windows.push(WindowMetrics {
            hours,
            counts,
            seats,
        });
    }

    let last_pushed_s = terminals
        .iter()
        .filter(|(_, row)| row.outcome == Terminal::Pushed)
        .map(|(_, row)| row.ts_s)
        .reduce(f64::max);
    let mut red_rows: Vec<(f64, String, String)> = terminals
        .iter()
        .filter(|(_, row)| row.outcome == Terminal::Red)
        .map(|(_, row)| (row.ts_s, row.seat.clone(), row.detail.clone()))
        .collect();
    red_rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    red_rows.truncate(3);

    Ok(QueueMetrics {
        now_s,
        queue_dir: queue_dir.to_path_buf(),
        visible_depth: tickets_present.then_some(queue_depth),
        visible_p0_depth: tickets_present.then_some(p0_depth),
        pregate_green,
        pregate_green_oldest_s: pregate_green_oldest_age
            .filter(|_| pregate_green_age_unknown == 0),
        waiting_pregate_green,
        oldest_visible_ticket_age_s: oldest_age.filter(|_| visible_age_unknown == 0),
        waiting_depth: tickets_present.then_some(waiting_depth),
        oldest_wait_s: oldest_wait_age.filter(|_| waiting_age_unknown == 0),
        stale_on_main,
        on_main_unknown,
        main_head_s,
        main_ref,
        main_history_truncated,
        git_error,
        visible_age_unknown,
        corrupt_lines,
        duplicate_rows,
        ambiguous_tickets,
        incomplete_final_line,
        truncated,
        coverage,
        windows,
        last_pushed_s,
        runs,
        red_rows,
        pushed_24h_p50_min,
        pushed_24h_known,
        pushed_24h_total,
    })
}

pub fn queue_metrics_json(m: &QueueMetrics) -> Value {
    let windows: Vec<_> = m
        .windows
        .iter()
        .map(|w| {
            let h = f64::from(w.hours);
            let mut value = w.counts.json(h, m.net_available());
            value["hours"] = json!(w.hours);
            value["seats"] = Value::Object(
                w.seats
                    .iter()
                    .map(|(k, s)| (k.clone(), s.json(h, m.net_available())))
                    .collect(),
            );
            value
        })
        .collect();
    json!({
        "admission_grade": false,
        "coverage": m.coverage.label(),
        "now_s": m.now_s,
        "queue_dir": m.queue_dir.to_string_lossy(),
        "visible_depth": m.visible_depth,
        "visible_p0_depth": m.visible_p0_depth,
        "pregate_green": m.visible_depth.map(|_| m.pregate_green),
        "pregate_green_oldest_s": m.pregate_green_oldest_s,
        "oldest_visible_ticket_age_s": m.oldest_visible_ticket_age_s,
        "waiting_depth": m.waiting_depth,
        "oldest_wait_s": m.oldest_wait_s,
        "stale_on_main": m.stale_on_main,
        "on_main_unknown": m.on_main_unknown,
        "main_head_s": m.main_head_s,
        "visible_age_unknown": m.visible_age_unknown,
        "corrupt_lines": m.corrupt_lines,
        "duplicate_rows": m.duplicate_rows,
        "ambiguous_tickets": m.ambiguous_tickets,
        "incomplete_final_line": m.incomplete_final_line,
        "truncated": m.truncated,
        "windows": windows,
    })
}

/// One test-name set in a red answer's detail (`new reds: a, b` or `red on main too: c`, scripts/land's `list`):
/// the names comma-separated, `I `/`U ` itemization prefixes stripped, `none` an empty set and a `(+N more)` tail
/// dropped (the names it stands for are not in the detail).
fn name_set(segment: &str) -> Vec<String> {
    segment
        .split(", ")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none" && !s.starts_with("(+"))
        .map(|s| s.strip_prefix("I ").or_else(|| s.strip_prefix("U ")).unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The tests a red answer's detail names: its `new reds:` set beside its `red on main too:` set, each cut at the
/// next `;`. A detail naming neither marker names no tests: `tests_unread`, never an empty list of failures.
fn red_tests(detail: &str) -> (Vec<String>, Vec<String>, bool) {
    let set = |marker: &str| -> Option<Vec<String>> {
        let at = detail.find(marker)?;
        let rest = &detail[at + marker.len()..];
        let end = rest.find(';').unwrap_or(rest.len());
        Some(name_set(&rest[..end]))
    };
    let new_reds = set("new reds: ");
    let on_main = set("red on main too: ");
    let unread = new_reds.is_none() && on_main.is_none();
    (new_reds.unwrap_or_default(), on_main.unwrap_or_default(), unread)
}

const DRIVER_PHASE_CACHE_CAP: usize = 8;

struct DriverPhaseEntry {
    dir_stamp: RunsStamp,
    newest_path: Option<PathBuf>,
    file_stamp: Option<RunsStamp>,
    phase: Option<String>,
}

impl HeapSize for DriverPhaseEntry {
    fn heap_bytes(&self) -> usize {
        self.newest_path
            .heap_bytes()
            .saturating_add(self.phase.heap_bytes())
    }
}

#[derive(Default)]
struct DriverPhaseCache {
    entries: Vec<(PathBuf, DriverPhaseEntry)>,
}

impl DriverPhaseCache {
    fn evict(&mut self, logs: &Path) {
        self.entries.retain(|(p, _)| p != logs);
    }

    fn put(&mut self, logs: PathBuf, entry: DriverPhaseEntry) {
        self.entries.retain(|(p, _)| p != &logs);
        while self.entries.len() >= DRIVER_PHASE_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((logs, entry));
    }
}

static DRIVER_PHASE_CACHE: OnceLock<Mutex<DriverPhaseCache>> = OnceLock::new();

fn driver_phase_cache() -> &'static Mutex<DriverPhaseCache> {
    DRIVER_PHASE_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![driver_phase_cache_census()]));
        Mutex::new(DriverPhaseCache::default())
    })
}

fn driver_phase_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "gates.land.queue_metrics_driver_phase",
        "land/lander/queue_metrics.rs:DRIVER_PHASE_CACHE",
        "DRIVER_PHASE_CACHE_CAP",
    )
    .bound(DRIVER_PHASE_CACHE_CAP);
    let Some(cache) = DRIVER_PHASE_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.of(st.entries.len(), &st.entries))
}

/// The driver phase the newest driver transcript last entered (`train`, `bisect` or `pre-gate`), read from its
/// bounded tail the way the runs history is read; None when no transcript or no phase line reads, never a guess.
/// Positive hints only, like mainsteps' driver_pushes: a transcript that never wrote one of the three lines says
/// nothing, and a stalled driver's phase is its last entered one, which is the evidence wanted here.
/// Cached by settled `(logs_dir_stamp, newest_path, file_stamp)` so unchanged passes read 0 bytes and skip `read_dir`.
pub fn driver_phase(queue_dir: &Path) -> Option<String> {
    const TAIL_BYTES: u64 = 256 * 1024;
    const DIR_ENTRIES: usize = 4096;
    let logs = queue_dir.join("logs");
    let dir_meta = match std::fs::symlink_metadata(&logs) {
        Ok(m) if m.file_type().is_dir() => m,
        _ => {
            if let Some(cache) = DRIVER_PHASE_CACHE.get() {
                cache.lock().unwrap_or_else(|e| e.into_inner()).evict(&logs);
            }
            return None;
        }
    };
    let dir_stamp = RunsStamp::from_meta(&dir_meta);
    let cached = {
        let mut cache = driver_phase_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.entries.iter().position(|(p, _)| p == &logs).and_then(|pos| {
            let entry = &cache.entries[pos].1;
            if entry.dir_stamp != dir_stamp {
                return None;
            }
            let hit = (entry.newest_path.clone(), entry.file_stamp, entry.phase.clone());
            if pos + 1 < cache.entries.len() {
                let moved = cache.entries.remove(pos);
                cache.entries.push(moved);
            }
            Some(hit)
        })
    };
    if let Some((newest_path, file_stamp, phase)) = cached {
        match (newest_path, file_stamp) {
            (None, None) => return phase,
            (Some(path), Some(expected)) => {
                if let Ok(m) = std::fs::symlink_metadata(&path) {
                    if m.file_type().is_file() && RunsStamp::from_meta(&m) == expected {
                        return phase;
                    }
                }
            }
            _ => {}
        }
    }
    let entries = std::fs::read_dir(&logs).ok()?;
    let mut newest: Option<((i64, i64, String), PathBuf)> = None;
    for (count, entry) in entries.flatten().enumerate() {
        if count >= DIR_ENTRIES {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !crate::watch::mainsteps::driver_log_name(&name) {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        let key = (
            std::os::unix::fs::MetadataExt::mtime(&meta),
            std::os::unix::fs::MetadataExt::mtime_nsec(&meta),
            name,
        );
        if newest.as_ref().is_none_or(|(at, _)| key > *at) {
            newest = Some((key, entry.path()));
        }
    }
    let Some((_, path)) = newest else {
        if stamp_is_settled(&dir_stamp)
            && std::fs::symlink_metadata(&logs).is_ok_and(|m| m.file_type().is_dir() && RunsStamp::from_meta(&m) == dir_stamp)
        {
            driver_phase_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
                logs,
                DriverPhaseEntry { dir_stamp, newest_path: None, file_stamp: None, phase: None },
            );
        }
        return None;
    };
    let (bytes, _, fmeta) = fleetd_infra::fs::read_no_follow_meta(&path, TAIL_BYTES, true).ok()?;
    let file_stamp = RunsStamp::from_meta(&fmeta);
    let text = String::from_utf8_lossy(&bytes);
    let mut phase = None;
    for line in text.lines().rev() {
        if line.contains("driving a train of") {
            phase = Some("train".into());
            break;
        }
        if line.contains("batch bisect") {
            phase = Some("bisect".into());
            break;
        }
        if line.contains("pre-gating") {
            phase = Some("pre-gate".into());
            break;
        }
    }
    if stamp_is_settled(&dir_stamp)
        && stamp_is_settled(&file_stamp)
        && std::fs::symlink_metadata(&logs).is_ok_and(|m| m.file_type().is_dir() && RunsStamp::from_meta(&m) == dir_stamp)
        && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file() && RunsStamp::from_meta(&m) == file_stamp)
    {
        driver_phase_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
            logs,
            DriverPhaseEntry {
                dir_stamp,
                newest_path: Some(path),
                file_stamp: Some(file_stamp),
                phase: phase.clone(),
            },
        );
    }
    phase
}

/// The stack's land layer reading (fleetd-bones stack_pass/layers.rs `land_layer`) from these metrics: the waiting
/// depth (visible tickets minus the ones the land repo's main already holds), the oldest waiting ticket's age and each
/// rolling window's terminal answers, so the stack and `fleet q land-queue` read one count. Beside them the stall
/// reading's evidence: the last pushed answer's time — the newer of that RESULT row and the land repo main head's
/// commit time, so a break-glass push that wrote no row still counts as a land — the driver phase the newest
/// transcript last entered, and the last 3 red answers with the tests their details name.
pub fn stack_reading(m: &QueueMetrics) -> fleetd_bones::stack_pass::layers::LandQueue {
    use fleetd_bones::stack_pass::layers::{LandP50, LandQueue, LandRed, LandWindow};
    let last_push_s = [m.last_pushed_s, m.main_head_s].into_iter().flatten().reduce(f64::max);
    let mut source = format!("{}/tickets and land_runs.jsonl, history {}", m.queue_dir.display(), m.coverage.label());
    match (&m.git_error, &m.main_ref) {
        (Some(why), _) => source.push_str(&format!(
            "; git unread ({why}): last land and stale tickets fall back to the RESULT rows and every ticket counts as waiting"
        )),
        (None, Some(git_ref)) => {
            source.push_str(&format!("; git {git_ref}"));
            if m.main_history_truncated {
                source.push_str(" (history truncated)");
            }
            if m.stale_on_main > 0 {
                source.push_str(&format!("; {} ticket(s) already on main", m.stale_on_main));
            }
            if m.on_main_unknown > 0 {
                source.push_str(&format!("; {} on-main unknown", m.on_main_unknown));
            }
        }
        (None, None) => {}
    }
    LandQueue {
        tickets: m.waiting_depth,
        qualified_not_pushed: m.waiting_depth.map(|_| m.waiting_pregate_green),
        oldest_wait_s: m.oldest_wait_s,
        last_push_s,
        driver_phase: driver_phase(&m.queue_dir),
        reds: m
            .red_rows
            .iter()
            .map(|(ts_s, seat, detail)| {
                let (new_reds, on_main, tests_unread) = red_tests(detail);
                LandRed { ts_s: *ts_s, seat: seat.clone(), new_reds, on_main, tests_unread }
            })
            .collect(),
        windows: m
            .windows
            .iter()
            .map(|w| LandWindow {
                hours: f64::from(w.hours),
                answers: w.counts.terminal,
                pushed: w.counts.pushed,
                red: w.counts.red,
                conflict: w.counts.conflict,
            })
            .collect(),
        p50_24h: (m.coverage == Coverage::Partial).then_some(LandP50 {
            p50_min: m.pushed_24h_p50_min,
            known: m.pushed_24h_known,
            total: m.pushed_24h_total,
        }),
        prices: {
            let pushed = m.runs.rows.values().flatten().filter(|r| r.ts_s <= m.now_s)
                .filter_map(|r| r.pushed_sha.as_deref()).collect();
            gate_prices(&m.queue_dir, m.last_pushed_s, m.now_s, &pushed)
        },
        source,
    }
}

const GATE_COSTS_TAIL_BYTES: u64 = 512 * 1024;
const GATE_COSTS_CACHE_CAP: usize = 16;
const GATE_COSTS_PROBE_BYTES: usize = 128;
const GATE_COSTS_RACY_NS: i128 = 2_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateCostKind {
    BaselineMatchingBase,
    TrainOrPregate,
    Other,
}

#[derive(Clone, Debug)]
struct GateCostRow {
    line_start: u64,
    at: f64,
    is_green_with_staging: bool,
    kind: GateCostKind,
    head: Option<String>,
    node: String,
    parts: Vec<(String, f64)>,
}

impl HeapSize for GateCostRow {
    fn heap_bytes(&self) -> usize {
        self.head
            .heap_bytes()
            .saturating_add(self.node.heap_bytes())
            .saturating_add(self.parts.heap_bytes())
    }
}

struct GateCostsCacheEntry {
    stamp: RunsStamp,
    offset: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    rows: Arc<VecDeque<GateCostRow>>,
}

impl HeapSize for GateCostsCacheEntry {
    fn heap_bytes(&self) -> usize {
        self.head_probe
            .heap_bytes()
            .saturating_add(self.tail_probe.heap_bytes())
            .saturating_add(self.rows.heap_bytes())
    }
}

#[derive(Default)]
struct GateCostsCache {
    entries: Vec<(PathBuf, GateCostsCacheEntry)>,
}

impl GateCostsCache {
    fn evict(&mut self, path: &Path) {
        self.entries.retain(|(p, _)| p != path);
    }

    fn put(&mut self, path: PathBuf, entry: GateCostsCacheEntry) {
        self.entries.retain(|(p, _)| p != &path);
        while self.entries.len() >= GATE_COSTS_CACHE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((path, entry));
    }
}

static GATE_COSTS_CACHE: OnceLock<Mutex<GateCostsCache>> = OnceLock::new();

fn gate_costs_cache() -> &'static Mutex<GateCostsCache> {
    GATE_COSTS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![gate_costs_cache_census()]));
        Mutex::new(GateCostsCache::default())
    })
}

fn gate_costs_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "gates.land.queue_metrics_gate_costs",
        "land/lander/queue_metrics.rs:GATE_COSTS_CACHE",
        "GATE_COSTS_CACHE_CAP",
    )
    .bound(GATE_COSTS_CACHE_CAP);
    let Some(cache) = GATE_COSTS_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.of(st.entries.len(), &st.entries))
}

fn evict_gate_costs_cache(path: &Path) {
    if let Some(cache) = GATE_COSTS_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).evict(path);
    }
}

#[cfg(test)]
thread_local! {
    static TEST_GATE_COSTS_NOW_SHIFT_NS: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
}

fn stamp_is_settled(stamp: &RunsStamp) -> bool {
    let mtime_ns = i128::from(stamp.mtime) * 1_000_000_000 + i128::from(stamp.mtime_nsec);
    let ctime_ns = i128::from(stamp.ctime) * 1_000_000_000 + i128::from(stamp.ctime_nsec);
    fleetd_infra::time::unix_now_ns().is_some_and(|now| {
        #[cfg(test)]
        let now = now.saturating_add(TEST_GATE_COSTS_NOW_SHIFT_NS.with(std::cell::Cell::get));
        now - mtime_ns.max(ctime_ns) >= GATE_COSTS_RACY_NS
    })
}

fn parse_gate_cost_row(line_start: u64, raw_line: &[u8]) -> Option<GateCostRow> {
    let row: Value = serde_json::from_slice(raw_line).ok()?;
    let at = row["at"].as_f64().filter(|&at| at > 0.0)?;
    let (Some(verdict @ ("green" | "red")), Some(node), Some(parts_obj)) = (
        row["verdict"].as_str(),
        row["node"].as_str(),
        row["parts"].as_object(),
    ) else {
        return None;
    };
    let cpu = |v: &Value| v["cpu_s"].as_u64();
    if node.is_empty() || node == "-" || !parts_obj.values().any(|v| cpu(v).is_some()) {
        return None;
    }
    let is_green_with_staging = verdict == "green" && cpu(&row["parts"]["staging"]).is_some();
    if !is_green_with_staging {
        return Some(GateCostRow {
            line_start,
            at,
            is_green_with_staging: false,
            kind: GateCostKind::Other,
            head: None,
            node: node.to_owned(),
            parts: Vec::new(),
        });
    }
    let head = row["head"]
        .as_str()
        .filter(|h| crate::land::git::is_oid(h))
        .map(str::to_owned);
    let kind = match (row["kind"].as_str(), head.as_deref()) {
        (Some("baseline"), Some(h)) if row["base"].as_str() == Some(h) => {
            GateCostKind::BaselineMatchingBase
        }
        (Some("train" | "pregate"), Some(_)) => GateCostKind::TrainOrPregate,
        _ => GateCostKind::Other,
    };
    let parts = if kind == GateCostKind::Other {
        Vec::new()
    } else {
        parts_obj
            .iter()
            .filter_map(|(part, cost)| cpu(cost).map(|s| (part.clone(), s as f64)))
            .collect()
    };
    Some(GateCostRow {
        line_start,
        at,
        is_green_with_staging: true,
        kind,
        head,
        node: node.to_owned(),
        parts,
    })
}

fn push_gate_cost_lines(complete: &[u8], base_offset: u64, out: &mut VecDeque<GateCostRow>) {
    let mut pos = 0usize;
    for raw in complete.split_inclusive(|&b| b == b'\n') {
        let line_start = base_offset + pos as u64;
        pos += raw.len();
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        if let Some(parsed) = parse_gate_cost_row(line_start, line) {
            out.push_back(parsed);
        }
    }
}

struct GateCostAppendCandidate {
    stamp: RunsStamp,
    offset: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    rows: Arc<VecDeque<GateCostRow>>,
}

fn read_head_probe_fh(fh: &mut std::fs::File, file_len: u64) -> io::Result<Vec<u8>> {
    let want = file_len.min(GATE_COSTS_PROBE_BYTES as u64) as usize;
    if want == 0 {
        return Ok(Vec::new());
    }
    fh.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; want];
    fh.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_head_probe(path: &Path, file_len: u64) -> io::Result<Vec<u8>> {
    let want = file_len.min(GATE_COSTS_PROBE_BYTES as u64) as usize;
    if want == 0 {
        return Ok(Vec::new());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    if !fh.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut buf = vec![0u8; want];
    fh.read_exact(&mut buf)?;
    Ok(buf)
}

struct GateCostsDelta {
    stamp: RunsStamp,
    buf: Vec<u8>,
    head_probe: Vec<u8>,
}

fn read_verified_gate_costs_delta(
    path: &Path,
    prev: &GateCostAppendCandidate,
) -> io::Result<Option<GateCostsDelta>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    let fmeta = fh.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if fmeta.dev() != prev.stamp.dev
        || fmeta.ino() != prev.stamp.ino
        || fmeta.len() <= prev.offset
        || fmeta.len() - prev.offset > GATE_COSTS_TAIL_BYTES
    {
        return Ok(None);
    }
    if !prev.head_probe.is_empty() {
        let mut head = vec![0u8; prev.head_probe.len()];
        fh.seek(SeekFrom::Start(0))?;
        if fh.read_exact(&mut head).is_err() || head != prev.head_probe {
            return Ok(None);
        }
    }
    let probe_len = prev.tail_probe.len();
    let Some(read_start) = prev.offset.checked_sub(probe_len as u64) else {
        return Ok(None);
    };
    let delta_total = fmeta.len().saturating_sub(read_start);
    let Ok(need) = usize::try_from(delta_total) else {
        return Ok(None);
    };
    fh.seek(SeekFrom::Start(read_start))?;
    let mut buf = Vec::with_capacity(need);
    (&mut fh).take(delta_total).read_to_end(&mut buf)?;
    if buf.len() != need || buf[..probe_len] != prev.tail_probe[..] {
        return Ok(None);
    }
    let head_probe = if prev.head_probe.len() == GATE_COSTS_PROBE_BYTES {
        prev.head_probe.clone()
    } else {
        read_head_probe_fh(&mut fh, fmeta.len())?
    };
    Ok(Some(GateCostsDelta {
        stamp: RunsStamp::from_meta(&fmeta),
        buf,
        head_probe,
    }))
}

fn load_gate_cost_rows(path: &Path) -> Result<Arc<VecDeque<GateCostRow>>, String> {
    let pre_stamp = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Some(RunsStamp::from_meta(&m)),
        Err(e) => {
            evict_gate_costs_cache(path);
            return Err(format!("{}: {e}", path.display()));
        }
        Ok(_) => {
            evict_gate_costs_cache(path);
            None
        }
    };

    if let Some(stamp) = pre_stamp {
        let candidate = {
            let mut cache = gate_costs_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cache.entries.iter().position(|(p, _)| p == path) {
                let entry = &cache.entries[pos].1;
                if entry.stamp == stamp && stamp_is_settled(&stamp) {
                    let hit = Arc::clone(&entry.rows);
                    if pos + 1 < cache.entries.len() {
                        let moved = cache.entries.remove(pos);
                        cache.entries.push(moved);
                    }
                    return Ok(hit);
                }
                if entry.stamp.dev == stamp.dev
                    && entry.stamp.ino == stamp.ino
                    && stamp.file_len > entry.offset
                    && stamp.file_len - entry.offset <= GATE_COSTS_TAIL_BYTES
                    && (entry.offset == 0 || !entry.tail_probe.is_empty())
                {
                    Some(GateCostAppendCandidate {
                        stamp: entry.stamp,
                        offset: entry.offset,
                        head_probe: entry.head_probe.clone(),
                        tail_probe: entry.tail_probe.clone(),
                        rows: Arc::clone(&entry.rows),
                    })
                } else {
                    cache.entries.remove(pos);
                    None
                }
            } else {
                None
            }
        };

        if let Some(prev) = candidate {
            match read_verified_gate_costs_delta(path, &prev) {
                Ok(Some(GateCostsDelta {
                    stamp: after_stamp,
                    buf,
                    head_probe: new_head,
                })) => {
                    let probe_len = prev.tail_probe.len();
                    let appended = &buf[probe_len..];
                    let complete_len = appended
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map_or(0, |i| i + 1);
                    let mut next = (*prev.rows).clone();
                    if complete_len > 0 {
                        push_gate_cost_lines(&appended[..complete_len], prev.offset, &mut next);
                    }
                    let keep_floor = after_stamp.file_len.saturating_sub(GATE_COSTS_TAIL_BYTES);
                    while next.front().is_some_and(|r| r.line_start < keep_floor) {
                        next.pop_front();
                    }
                    let (new_offset, new_probe) = if complete_len > 0 {
                        let consumed = probe_len + complete_len;
                        let keep = GATE_COSTS_PROBE_BYTES.min(consumed);
                        (
                            prev.offset + complete_len as u64,
                            buf[consumed - keep..consumed].to_vec(),
                        )
                    } else {
                        (prev.offset, prev.tail_probe)
                    };
                    let rows = Arc::new(next);
                    if std::fs::symlink_metadata(path).is_ok_and(|post| {
                        post.file_type().is_file() && RunsStamp::from_meta(&post) == after_stamp
                    }) {
                        let mut cache =
                            gate_costs_cache().lock().unwrap_or_else(|e| e.into_inner());
                        cache.put(
                            path.to_path_buf(),
                            GateCostsCacheEntry {
                                stamp: after_stamp,
                                offset: new_offset,
                                head_probe: new_head,
                                tail_probe: new_probe,
                                rows: Arc::clone(&rows),
                            },
                        );
                    }
                    return Ok(rows);
                }
                Ok(None) => {
                    let mut cache = gate_costs_cache().lock().unwrap_or_else(|e| e.into_inner());
                    cache
                        .entries
                        .retain(|(p, e)| p != path || e.stamp != prev.stamp);
                }
                Err(e) => {
                    evict_gate_costs_cache(path);
                    return Err(format!("{}: {e}", path.display()));
                }
            }
        }
    }

    let (bytes, cut, fmeta) =
        fleetd_infra::fs::read_no_follow_meta(path, GATE_COSTS_TAIL_BYTES + 1, true)
            .map_err(|e| {
                evict_gate_costs_cache(path);
                format!("{}: {e}", path.display())
            })?;
    let (complete_rel, end_in_bytes, _, _) = runs_tail_range(&bytes, GATE_COSTS_TAIL_BYTES, cut);
    let complete = &bytes[complete_rel..end_in_bytes];
    let file_len = fmeta.len();
    let read_base = file_len.saturating_sub(bytes.len() as u64);
    let complete_start = read_base + complete_rel as u64;
    let mut rows = VecDeque::new();
    push_gate_cost_lines(complete, complete_start, &mut rows);
    let rows = Arc::new(rows);
    let new_offset = read_base + end_in_bytes as u64;
    let at_line_boundary = new_offset == 0 || (end_in_bytes > 0 && bytes[end_in_bytes - 1] == b'\n');
    if fmeta.is_file() && at_line_boundary {
        let after_stamp = RunsStamp::from_meta(&fmeta);
        if std::fs::symlink_metadata(path).is_ok_and(|post| {
            post.file_type().is_file() && RunsStamp::from_meta(&post) == after_stamp
        }) {
            let keep = GATE_COSTS_PROBE_BYTES.min(end_in_bytes);
            let tail_probe = bytes[end_in_bytes - keep..end_in_bytes].to_vec();
            let head_probe = if read_base == 0 {
                let keep_head = GATE_COSTS_PROBE_BYTES.min(bytes.len());
                bytes[..keep_head].to_vec()
            } else {
                read_head_probe(path, file_len).map_err(|e| {
                    evict_gate_costs_cache(path);
                    format!("{}: {e}", path.display())
                })?
            };
            let mut cache = gate_costs_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.put(
                path.to_path_buf(),
                GateCostsCacheEntry {
                    stamp: after_stamp,
                    offset: new_offset,
                    head_probe,
                    tail_probe,
                    rows: Arc::clone(&rows),
                },
            );
        }
    } else {
        evict_gate_costs_cache(path);
    }
    Ok(rows)
}

/// The parts' prices from the newest rows of `gate-costs.jsonl` (scripts/land `gate_costs`: one row per judged default
/// gate, with its node and the CPU seconds of each part). Only green gates are compared: a red one stops early. A part
/// needs two green gates now and three before them on one node, and at least a minute of CPU, under which a price is noise.
fn gate_prices(queue_dir: &Path, last_push_s: Option<f64>, now_s: f64, pushed: &HashSet<&str>) -> Result<fleetd_bones::stack_pass::layers::GatePrices, String> {
    use fleetd_bones::stack_pass::layers::{GatePrices, PartPrice};
    const MIN_CPU_S: f64 = 60.0;
    let path = queue_dir.join("gate-costs.jsonl");
    let rows = load_gate_cost_rows(&path)?;
    let mut newest_s: Option<f64> = None;
    let mut costs: BTreeMap<(String, String), Vec<f64>> = BTreeMap::new();
    for row in rows.iter() {
        if row.at > now_s {
            continue;
        }
        // Even a red gate shows the writer is alive. A timestamp alone does not.
        newest_s = Some(newest_s.map_or(row.at, |n| n.max(row.at)));
        // Staging is absent from selective gates. A green train may never be pushed; join the
        // exact head to typed pushed results, not the candidate's tip, free text or a ticket count.
        if !row.is_green_with_staging {
            continue;
        }
        match row.kind {
            GateCostKind::BaselineMatchingBase => (),
            GateCostKind::TrainOrPregate
                if row.head.as_deref().is_some_and(|h| pushed.contains(h)) => (),
            _ => continue,
        }
        for (part, seconds) in &row.parts {
            costs.entry((row.node.clone(), part.clone())).or_default().push(*seconds);
        }
    }
    let newest_s = newest_s.ok_or_else(|| format!("{}: no row reads", path.display()))?;
    let parts = costs.into_iter().filter_map(|((node, part), c)| {
        let (before, now) = c.split_at(c.len().checked_sub(2)?);
        let before = &before[before.len().saturating_sub(5)..];
        let before_s = before.iter().copied().fold(0.0, f64::max);
        (before.len() >= 3 && before_s >= MIN_CPU_S).then(|| PartPrice { part, node, now_s: now.iter().copied().fold(f64::INFINITY, f64::min), before_s })
    }).collect();
    Ok(GatePrices { newest_s, last_push_s, parts })
}

pub fn format_queue_metrics(m: &QueueMetrics) -> Vec<String> {
    let depth = |n: Option<u64>| n.map_or_else(|| "unavailable".into(), |n| n.to_string());
    let age = m
        .oldest_visible_ticket_age_s
        .map_or_else(|| "unavailable".into(), |s| format!("{s:.0}s"));
    let mut out = vec![format!(
        "land-queue: not admission-grade; coverage={} visible_depth={} visible_p0_depth={} pregate_green={} oldest_visible={} visible_age_unknown={} corrupt_lines={} duplicate_rows={} ambiguous_tickets={} truncated={} incomplete_final_line={}",
        m.coverage.label(), depth(m.visible_depth), depth(m.visible_p0_depth), depth(m.visible_depth.map(|_| m.pregate_green)), age, m.visible_age_unknown,
        m.corrupt_lines, m.duplicate_rows, m.ambiguous_tickets, m.truncated, m.incomplete_final_line,
    )];
    if m.visible_depth.is_some() {
        out.push(format!(
            "  waiting: depth={} oldest={} stale_on_main={} on_main_unknown={}{}{}",
            depth(m.waiting_depth),
            m.oldest_wait_s.map_or_else(|| "unavailable".into(), |s| format!("{s:.0}s")),
            m.stale_on_main,
            m.on_main_unknown,
            m.main_ref.as_deref().map_or(String::new(), |r| format!("; git {r}")),
            m.git_error.as_deref().map_or(String::new(), |w| format!("; git unread ({w})")),
        ));
    }
    for w in &m.windows {
        out.push(format!(
            "  {:>2}h: {}",
            w.hours,
            w.counts.text(f64::from(w.hours), m.net_available())
        ));
    }
    if let Some(w) = m.windows.last() {
        for (seat, s) in &w.seats {
            out.push(format!(
                "  seat {seat}: {}",
                s.text(f64::from(w.hours), m.net_available())
            ));
        }
    }
    out
}

pub struct QueueMetricsProjection;

impl Body for QueueMetricsProjection {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        if args.iter().any(|a| a == "--help" || a == "-h") {
            return Some(vec![
                "usage: fleet q land-queue [--queue-dir PATH] [--json]".into(),
            ]);
        }
        let dir = args
            .iter()
            .position(|a| a == "--queue-dir")
            .and_then(|i| args.get(i + 1))
            .map(PathBuf::from)
            .unwrap_or_else(resolve_queue_dir);
        let as_json = args.iter().any(|a| a == "--json");
        let now_s = secs(SystemTime::now());
        match collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES) {
            Ok(m) if as_json => Some(vec![queue_metrics_json(&m).to_string()]),
            Ok(m) => Some(format_queue_metrics(&m)),
            Err(why) if as_json => Some(vec![json!({
                "admission_grade": false, "coverage": "unavailable", "error": why,
            })
            .to_string()]),
            Err(why) => Some(vec![format!(
                "land-queue: not admission-grade; coverage=unavailable ({why})"
            )]),
        }
    }
}

pub fn mount_projection(bones: &Bones) -> Result<(), String> {
    bones.project(
        PROJECTION,
        4,
        Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: false,
            doc: "visible shell queue and rolling observed activity (not admission-grade)".into(),
            body: Box::new(QueueMetricsProjection),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("qmetrics-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tickets")).unwrap();
        dir
    }

    #[test]
    fn matched_windows_observed_service_per_seat_and_oldest_visible_age() {
        let dir = scratch("windows");
        let now_s: f64 = 1_796_731_200.0;
        let t1_enq_ns: u64 = ((now_s - 600.0) as u64) * 1_000_000_000; // 10m ago (in 1h, 6h, 24h)
        let t2_enq_ns: u64 = ((now_s - 7200.0) as u64) * 1_000_000_000; // 2h ago (in 6h, 24h)
        std::fs::write(
            dir.join(format!("tickets/{t1_enq_ns}-1-1")),
            format!("tip a\npriority p0\nenqueued_ns {t1_enq_ns}\nseat neon\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join(format!("tickets/{t2_enq_ns}-1-2")),
            format!("tip b\npriority normal\nenqueued_ns {t2_enq_ns}\nseat codex\n"),
        )
        .unwrap();
        // Hidden staging file must be ignored.
        std::fs::write(dir.join("tickets/.inflight"), "tip c\npriority p0\n").unwrap();

        let r1_ns: u64 = ((now_s - 1800.0) as u64) * 1_000_000_000; // 30m ago
        let r2_ns: u64 = ((now_s - 1200.0) as u64) * 1_000_000_000; // 20m ago
        let r3_ns: u64 = ((now_s - 900.0) as u64) * 1_000_000_000; // 15m ago
        let r4_ns: u64 = ((now_s - 10_800.0) as u64) * 1_000_000_000; // 3h ago
        let runs = [
            json!({"ts": "2026-12-08T11:40:00Z", "ticket": format!("{r1_ns}-2-1"), "seat": "neon", "outcome": "pushed", "door_wait_s": 600.0}).to_string(),
            json!({"ts": "2026-12-08T11:45:00Z", "ticket": format!("{r2_ns}-2-2"), "seat": "neon", "outcome": "already", "door_wait_s": 300.0}).to_string(),
            json!({"ts": "2026-12-08T11:50:00Z", "ticket": format!("{r3_ns}-2-3"), "seat": "codex", "outcome": "red", "door_wait_s": 300.0}).to_string(),
            json!({"ts": "2026-12-08T09:10:00Z", "ticket": format!("{r4_ns}-2-4"), "seat": "codex", "outcome": "conflict", "door_wait_s": 600.0}).to_string(),
            json!({"ts": "2026-12-07T08:00:00Z", "ticket": "1796630000000000000-2-5", "seat": "old", "outcome": "error", "door_wait_s": 10.0}).to_string(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(dir.join("land_runs.jsonl"), runs).unwrap();

        let m = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m.visible_depth, Some(2));
        assert_eq!(m.visible_p0_depth, Some(1));
        assert!((m.oldest_visible_ticket_age_s.unwrap() - 7200.0).abs() < 1.0);
        assert_eq!(m.corrupt_lines, 0);
        assert!(!m.truncated);

        // 1h: four observed arrivals, three terminals, one pushed ticket.
        let w1 = &m.windows[0];
        assert_eq!(w1.hours, 1);
        assert_eq!(w1.counts.arrivals, 4);
        assert_eq!(w1.counts.terminal, 3);
        assert_eq!(w1.counts.pushed, 1);
        assert_eq!(w1.counts.red, 1);
        assert_eq!(w1.counts.net_per_h(1.0, true), Some(-1.0));
        assert_eq!(w1.counts.already, 1);
        let neon = &w1.seats["neon"];
        assert_eq!(neon.arrivals, 3);
        assert_eq!(neon.pushed, 1);
        let codex = &w1.seats["codex"];
        assert_eq!(codex.arrivals, 1);
        assert_eq!(codex.red, 1);

        // 6h: six observed arrivals, four terminals including one conflict.
        let w6 = &m.windows[1];
        assert_eq!(w6.hours, 6);
        assert_eq!(w6.counts.arrivals, 6);
        assert_eq!(w6.counts.terminal, 4);
        assert_eq!(w6.counts.conflict, 1);

        let lines = format_queue_metrics(&m);
        assert!(lines
            .iter()
            .any(|l| l.contains("visible_depth=2") && l.contains("visible_p0_depth=1")));
        let doc = queue_metrics_json(&m);
        assert_eq!(doc["visible_depth"], 2);
        assert_eq!(doc["windows"][0]["pushed"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stack's stall reading evidence: the rows carry the last pushed answer's time and each red answer's detail;
    /// stack_reading parses the details into the named tests and the red-on-main share, never inventing a test name a
    /// detail does not carry, and the newest driver transcript's last phase line names the driver's phase.
    #[test]
    fn red_details_last_push_and_driver_phase_read_through_to_the_stack() {
        let dir = scratch("stall-evidence");
        let now_s: f64 = 1_796_731_200.0;
        let enq_ns: u64 = ((now_s - 900.0) as u64) * 1_000_000_000;
        std::fs::write(
            dir.join(format!("tickets/{enq_ns}-1-1")),
            format!("tip a\npriority p0\nenqueued_ns {enq_ns}\nseat neon\n"),
        )
        .unwrap();
        let detail_new = "alone onto main abc (pre-gate): job job_1 on deadbeef; new reds: suite:tests/suite.rs::one_copy::a_red, I suite:tests/suite.rs::other::b_red; red on main too: U suite:tests/suite.rs::one_copy::inherited";
        let detail_blank = "red with no detail from its answer (answer train)";
        let rows = [
            json!({"ts": "2026-12-08T10:00:00Z", "ticket": "1796720000000000000-2-1", "seat": "neon", "outcome": "pushed", "door_wait_s": 60.0}).to_string(),
            json!({"ts": "2026-12-08T11:00:00Z", "ticket": "1796721000000000000-2-2", "seat": "neon", "outcome": "red", "door_wait_s": 60.0, "detail": detail_new}).to_string(),
            json!({"ts": "2026-12-08T11:30:00Z", "ticket": "1796722000000000000-2-3", "seat": "codex", "outcome": "red", "door_wait_s": 60.0, "detail": detail_blank}).to_string(),
            json!({"ts": "2026-12-08T11:40:00Z", "ticket": "1796723000000000000-2-4", "seat": "neon", "outcome": "pushed", "door_wait_s": 60.0}).to_string(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(dir.join("land_runs.jsonl"), rows).unwrap();
        let m = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        let reading = stack_reading(&m);
        // The last pushed answer is the 11:40 one (1_796_724_000 + 2400 = ts parse), whatever later rows say.
        let expect_push = parse_rfc3339_utc("2026-12-08T11:40:00Z").unwrap();
        assert_eq!(reading.last_push_s, Some(expect_push), "{reading:?}");
        assert_eq!(reading.reds.len(), 2, "{reading:?}");
        // Newest first: the blank detail names no tests and reads tests_unread, never an empty list of failures.
        assert_eq!(reading.reds[0].seat, "codex", "{reading:?}");
        assert!(reading.reds[0].tests_unread, "{reading:?}");
        assert_eq!(reading.reds[1].seat, "neon", "{reading:?}");
        assert!(!reading.reds[1].tests_unread, "{reading:?}");
        assert_eq!(
            reading.reds[1].new_reds,
            vec![
                "suite:tests/suite.rs::one_copy::a_red".to_string(),
                "suite:tests/suite.rs::other::b_red".to_string()
            ],
            "I/U prefixes stripped: {reading:?}"
        );
        assert_eq!(reading.reds[1].on_main, vec!["suite:tests/suite.rs::one_copy::inherited".to_string()], "{reading:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The newest driver transcript's last phase line, read from its bounded tail: a train, a bisect or a pre-gate;
    /// no transcript or no phase line is None, never a guess.
    #[test]
    fn driver_phase_reads_the_newest_transcripts_last_phase_line() {
        let dir = scratch("driver-phase");
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        assert_eq!(driver_phase(&dir), None, "no logs read yet");
        std::fs::write(
            logs.join("driver.1796720000000000000-1-1.4242.log"),
            "land: driver 1 for dest\nland: pre-gating 2 tip(s) alone, each on main as it starts\nland: driving a train of 3 tip(s); 1 pre-gate(s) still running\n",
        )
        .unwrap();
        assert_eq!(driver_phase(&dir).as_deref(), Some("train"), "the last phase line wins");
        std::fs::write(
            logs.join("driver.1796720000000000000-1-1.4242.log"),
            "land: driver 1 for dest\nland: red with 4 tips (job job_1); batch bisect: the first 2 on main\n",
        )
        .unwrap();
        assert_eq!(driver_phase(&dir).as_deref(), Some("bisect"));
        std::fs::write(
            logs.join("driver.1796720000000000000-1-1.4242.log"),
            "land: driver 1 for dest\nland: pre-gating 2 tip(s) alone, each on main as it starts\n",
        )
        .unwrap();
        assert_eq!(driver_phase(&dir).as_deref(), Some("pre-gate"));
        std::fs::write(logs.join("driver.1796720000000000000-1-1.4242.log"), "land: driver 1 for dest\nland: idle\n").unwrap();
        assert_eq!(driver_phase(&dir), None, "no phase line is no phase, never a guess");
        std::fs::write(logs.join("not-a-driver.log"), "land: driving a train of 9 tip(s)\n").unwrap();
        assert_eq!(driver_phase(&dir), None, "a file that is no driver transcript is never read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn part_prices_compare_green_gates_of_one_node_and_leave_one_odd_run_out() {
        let dir = scratch("prices");
        let read = |last_push| gate_prices(&dir, last_push, 120.0, &HashSet::new());
        let row = |at: u64, node: &str, verdict: &str, checks: u64| {
            let parts = json!({"checks": {"cpu_s": checks, "wall_s": 9}, "staging": {"cpu_s": 3, "wall_s": 1}});
            let head = format!("{at:040x}");
            json!({"at": at, "kind": "baseline", "head": head, "base": head, "node": node, "verdict": verdict, "parts": parts}).to_string() + "\n"
        };
        assert!(read(None).unwrap_err().contains("gate-costs.jsonl"), "no file is no reading, and says which");
        let mut text = String::from("cut off line\n");
        for (i, checks) in [230, 12, 245].into_iter().enumerate() {
            text += &row(100 + i as u64, "fast", "green", checks);
        }
        text += &row(110, "slow", "green", 616);
        text += &row(111, "fast", "red", 9000);
        text += &row(112, "fast", "green", 480);
        std::fs::write(dir.join("gate-costs.jsonl"), &text).unwrap();
        assert_eq!(read(None).unwrap().parts, vec![], "two before is one too few");
        std::fs::write(dir.join("gate-costs.jsonl"), text.clone() + &row(113, "fast", "green", 240)).unwrap();
        let got = read(Some(120.0)).unwrap();
        assert_eq!((got.newest_s, got.last_push_s), (113.0, Some(120.0)));
        let checks = |got: &fleetd_bones::stack_pass::layers::GatePrices| {
            assert_eq!(got.parts.len(), 1, "the slow node has one gate, and three seconds are no price: {got:?}");
            (got.parts[0].part.clone(), got.parts[0].node.clone(), got.parts[0].now_s, got.parts[0].before_s)
        };
        assert_eq!(checks(&got), ("checks".into(), "fast".into(), 240.0, 245.0), "one dear run is an odd run");
        std::fs::write(dir.join("gate-costs.jsonl"), text + &row(113, "fast", "green", 490)).unwrap();
        assert_eq!(checks(&read(None).unwrap()), ("checks".into(), "fast".into(), 480.0, 245.0), "two in a row are its price");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn queue_metrics_thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            })
            .unwrap_or(0)
    }

    #[test]
    fn gate_prices_caches_unchanged_and_seeks_on_append_with_rchar_bound_and_parity() {
        use std::io::Write as _;
        let dir = scratch("prices-rchar");
        let path = dir.join("gate-costs.jsonl");
        let make_row = |at: u64, node: &str, verdict: &str, checks: u64| {
            let parts = json!({
                "checks": {"cpu_s": checks, "wall_s": 9},
                "staging": {"cpu_s": 3, "wall_s": 1},
                "pad": "x".repeat(220)
            });
            let head = format!("{at:040x}");
            json!({"at": at, "kind": "baseline", "head": head, "base": head, "node": node, "verdict": verdict, "parts": parts})
                .to_string()
                + "\n"
        };

        // Write >512 KiB of gate-costs.jsonl (matching live ~591 KiB file).
        let mut f = std::fs::File::create(&path).unwrap();
        let mut at = 1_000u64;
        let mut total = 0usize;
        while total < 600 * 1024 {
            let line = make_row(at, "fast", "green", 240);
            f.write_all(line.as_bytes()).unwrap();
            total += line.len();
            at += 1;
        }
        f.flush().unwrap();
        drop(f);
        struct GateCostsShiftGuard(i128);
        impl Drop for GateCostsShiftGuard {
            fn drop(&mut self) {
                TEST_GATE_COSTS_NOW_SHIFT_NS.with(|c| c.set(self.0));
            }
        }
        let prev_shift = TEST_GATE_COSTS_NOW_SHIFT_NS.with(|c| {
            let p = c.get();
            c.set(10_000_000_000);
            p
        });
        let _shift_guard = GateCostsShiftGuard(prev_shift);

        let pushed = HashSet::new();
        let first = gate_prices(&dir, Some(at as f64), (at + 100) as f64, &pushed).unwrap();
        assert_eq!(first.newest_s, (at - 1) as f64);
        assert_eq!(first.parts.len(), 1);
        assert_eq!(first.parts[0].now_s, 240.0);

        // 10 unchanged settled calls must read ~0 bytes (not 10 x 512 KiB = 5 MiB).
        #[cfg(target_os = "linux")]
        let r0 = queue_metrics_thread_rchar();
        for _ in 0..10 {
            let got = gate_prices(&dir, Some(at as f64), (at + 100) as f64, &pushed).unwrap();
            assert_eq!(got, first);
        }
        #[cfg(target_os = "linux")]
        {
            let unchanged_rchar = queue_metrics_thread_rchar().saturating_sub(r0);
            eprintln!("[METRIC gate_prices_10_unchanged] rchar={unchanged_rchar} bytes");
            assert!(
                unchanged_rchar < 32 * 1024,
                "10 unchanged settled gate_prices calls must read < 32 KiB, got {unchanged_rchar} bytes"
            );
        }

        // 5 small appends must read O(delta) bytes (not 5 x 512 KiB = 2.5 MiB) and reflect the new prices.
        #[cfg(target_os = "linux")]
        let r1 = queue_metrics_thread_rchar();
        for checks in [480u64, 490, 500, 510, 520] {
            let mut af = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            af.write_all(make_row(at, "fast", "green", checks).as_bytes()).unwrap();
            drop(af);
            let got = gate_prices(&dir, Some(at as f64), (at + 100) as f64, &pushed).unwrap();
            assert_eq!(got.newest_s, at as f64);
            at += 1;
        }
        #[cfg(target_os = "linux")]
        {
            let append_rchar = queue_metrics_thread_rchar().saturating_sub(r1);
            eprintln!("[METRIC gate_prices_5_appends] rchar={append_rchar} bytes");
            assert!(
                append_rchar < 64 * 1024,
                "5 small appends to >512 KiB gate-costs.jsonl must read < 64 KiB, got {append_rchar} bytes"
            );
        }
        let after_appends = gate_prices(&dir, Some(at as f64), (at + 100) as f64, &pushed).unwrap();
        assert_eq!(after_appends.parts[0].now_s, 510.0, "min of last two (510, 520)");

        // Growing in-place rewrite on same inode (changes bytes before prior offset AND grows) must reset via 128-byte probe.
        {
            let mut rw = std::fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
            let mut body = String::new();
            for i in 0..5u64 {
                body.push_str(&make_row(1_500 + i, "fast", "green", 300));
            }
            while body.len() < total + 4096 {
                body.push_str(&make_row(1_600, "fast", "green", 300));
            }
            rw.write_all(body.as_bytes()).unwrap();
            rw.flush().unwrap();
        }
        let after_growing_rewrite = gate_prices(&dir, Some(1_700.0), 1_700.0, &pushed).unwrap();
        assert_eq!(after_growing_rewrite.newest_s, 1_600.0);
        assert_eq!(after_growing_rewrite.parts[0].now_s, 300.0, "128-byte probe must catch growing in-place rewrite");

        // Truncation resets cleanly.
        std::fs::write(&path, make_row(2_000, "slow", "green", 300)).unwrap();
        let after_trunc = gate_prices(&dir, None, 2_100.0, &pushed).unwrap();
        assert_eq!(after_trunc.newest_s, 2_000.0);
        assert!(after_trunc.parts.is_empty(), "single row has too few samples for a price");

        // Atomic rename (new inode) resets cleanly.
        let tmp = dir.join("gate-costs.jsonl.new");
        std::fs::write(&tmp, make_row(2_500, "slow", "green", 310)).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let after_rot = gate_prices(&dir, None, 2_600.0, &pushed).unwrap();
        assert_eq!(after_rot.newest_s, 2_500.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_prices_handles_first_partial_line_empty_and_oversized_partial_without_panicking() {
        use std::io::Write as _;
        let dir = scratch("prices-first-partial");
        let path = dir.join("gate-costs.jsonl");
        let pushed = HashSet::new();
        let make_row = |at: u64| {
            let parts = json!({"checks": {"cpu_s": 240, "wall_s": 9}, "staging": {"cpu_s": 3, "wall_s": 1}});
            let head = format!("{at:040x}");
            json!({"at": at, "kind": "baseline", "head": head, "base": head, "node": "fast", "verdict": "green", "parts": parts})
                .to_string()
        };

        // 1. Empty file must return Err("no row reads") cleanly, not panic.
        std::fs::write(&path, b"").unwrap();
        assert!(
            gate_prices(&dir, None, 5_000.0, &pushed)
                .unwrap_err()
                .contains("no row reads")
        );

        // 2. First partial line (no trailing '\n', empty runs_tail) must not panic on offset math,
        // and completing it on the next append must parse cleanly.
        let full = make_row(3_000);
        let (prefix, suffix) = full.split_at(full.len() / 2);
        std::fs::write(&path, prefix.as_bytes()).unwrap();
        assert!(
            gate_prices(&dir, None, 5_000.0, &pushed)
                .unwrap_err()
                .contains("no row reads")
        );
        {
            let mut af = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(af, "{suffix}").unwrap();
        }
        let completed = gate_prices(&dir, None, 5_000.0, &pushed).unwrap();
        assert_eq!(completed.newest_s, 3_000.0);

        // 3. Oversized single partial line (> 512 KiB without '\n') must not panic or poison the cache.
        let giant = vec![b'x'; (GATE_COSTS_TAIL_BYTES as usize) + 1024];
        std::fs::write(&path, &giant).unwrap();
        assert!(
            gate_prices(&dir, None, 5_000.0, &pushed)
                .unwrap_err()
                .contains("no row reads")
        );
        {
            let mut af = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(af, "\n{}", make_row(4_000)).unwrap();
        }
        let after_giant = gate_prices(&dir, None, 5_000.0, &pushed).unwrap();
        assert_eq!(after_giant.newest_s, 4_000.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_prices_follow_pushed_whole_gates_not_probes_or_partial_rows() {
        use fleetd_bones::stack_pass::{layers::{land_layer, Bound, LayerReads, LayerSettings, Taken}, LayerState};
        let dir = scratch("published-prices");
        let now = 1_796_731_200.0;
        let grade = || {
            let m = collect_queue_metrics(&dir, now, DEFAULT_MAX_RUNS_BYTES).unwrap();
            let reads = LayerReads {
                bound: Bound { land: true, ..Default::default() },
                land: Some(Taken { asked: now, good: Some((now, stack_reading(&m))), why: None }),
                ..Default::default()
            };
            land_layer(1.0, 1.0, &LayerSettings::defaults(), &reads, now).into_iter()
                .find(|i| i.item == "gate part prices").unwrap()
        };
        assert_eq!(grade().state, LayerState::Unmeasured, "idle hub, no file");
        let mut runs = String::new();
        let mut costs = String::new();
        for (i, cpu) in [120, 120, 120, 240, 240].into_iter().enumerate() {
            let head = format!("{:040x}", i + 1);
            let at = now - (4 - i) as f64 * 2100.0 - 30.0;
            runs += &(json!({"ticket": i.to_string(), "ts": at + 15.0, "outcome": "pushed",
                "pushed": {"ref":"refs/heads/main", "sha":head}}).to_string() + "\n");
            costs += &(json!({"at":at, "node":"fast", "kind":"train", "head":head, "verdict":"green",
                "parts":{"checks":{"cpu_s":cpu},"staging":{"cpu_s":1}}}).to_string() + "\n");
        }
        std::fs::write(dir.join("land_runs.jsonl"), runs).unwrap();
        let missing = grade();
        let path = dir.join("gate-costs.jsonl");
        std::fs::write(&path, &costs).unwrap();
        let dear = grade();
        assert!(dear.state == LayerState::Broken && dear.reading.contains("2.0x"), "{dear:?}");
        let mut extra = costs.clone();
        for (i, kind) in ["pregate", "train", "train"].into_iter().enumerate() {
            let mut parts = json!({"checks":{"cpu_s":60},"staging":{"cpu_s":1}});
            if i == 2 { parts.as_object_mut().unwrap().remove("staging"); }
            extra += &(json!({"at":now-10.0, "node":"fast", "kind":kind, "verdict":"green", "parts":parts,
                "head":format!("{:040x}", if i == 2 { 5 } else { 9 })}).to_string() + "\n");
            std::fs::write(&path, &extra).unwrap();
            assert_eq!(grade(), dear, "unpublished or selective gate {i} cannot erase the rise");
        }
        let stale = costs.lines().next().unwrap();
        std::fs::write(&path, format!("{stale}\n{}\n", json!({"at":now}))).unwrap();
        assert_eq!(grade().state, LayerState::Broken, "a timestamp without costs is not a fresh price");
        std::fs::write(&path, "bad row\n").unwrap();
        assert_eq!(grade().state, LayerState::Broken, "lost all prices while landing");
        assert_eq!(missing.state, LayerState::Broken, "active hub, no file: {missing:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn driver_phase_refuses_symlinks_fail_closed() {
        let dir = scratch("driver-phase-symlink");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("driver.1796720000000000000-1-1.4242.log");
        std::fs::write(&target, "land: driving a train of 3 tip(s)\n").unwrap();
        // A symlinked logs/ directory must fail closed (None), never follow into outside/.
        let logs = dir.join("logs");
        std::os::unix::fs::symlink(&outside, &logs).unwrap();
        assert_eq!(driver_phase(&dir), None, "symlinked logs dir must fail closed");
        std::fs::remove_file(&logs).unwrap();
        // A symlinked driver log inside a real logs/ directory must also be ignored.
        std::fs::create_dir_all(&logs).unwrap();
        std::os::unix::fs::symlink(&target, logs.join("driver.1796720000000000000-1-1.4242.log")).unwrap();
        assert_eq!(driver_phase(&dir), None, "symlinked driver log must fail closed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_symlinks_fail_closed() {
        let dir = scratch("symlink");
        let target = dir.join("real.jsonl");
        std::fs::write(&target, "").unwrap();
        symlink(&target, dir.join("land_runs.jsonl")).unwrap();
        let err = collect_queue_metrics(&dir, 1_796_731_200.0, DEFAULT_MAX_RUNS_BYTES).unwrap_err();
        assert!(!err.is_empty());

        let _ = std::fs::remove_file(dir.join("land_runs.jsonl"));
        let real_t = dir.join("real_ticket");
        std::fs::write(&real_t, "tip a\npriority p0\n").unwrap();
        symlink(&real_t, dir.join("tickets/1796731000000000000-1-1")).unwrap();
        let err2 =
            collect_queue_metrics(&dir, 1_796_731_200.0, DEFAULT_MAX_RUNS_BYTES).unwrap_err();
        assert!(err2.contains("symlink"), "expected symlink refusal: {err2}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_corrupt_lines_without_panicking_or_dropping_valid_rows() {
        let dir = scratch("corrupt");
        let now_s: f64 = 1_796_731_200.0;
        let r1_ns: u64 = ((now_s - 300.0) as u64) * 1_000_000_000;
        let valid = json!({
            "ts": "2026-12-08T11:58:00Z",
            "ticket": format!("{r1_ns}-1-1"),
            "seat": "neon",
            "outcome": "pushed",
            "door_wait_s": 180.0
        })
        .to_string();
        let bad_ts = json!({"ts": "bad-ts", "ticket": "x", "outcome": "red"}).to_string();
        let body = format!("{{not json\n{valid}\n{bad_ts}\n");
        std::fs::write(dir.join("land_runs.jsonl"), body).unwrap();
        let m = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m.corrupt_lines, 2);
        assert_eq!(m.windows[0].counts.pushed, 1);
        assert_eq!(m.windows[0].counts.terminal, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn observes_unique_shell_terminals_and_never_claims_admission_grade() {
        let dir = scratch("shell-observations");
        let now = 1_796_731_200.0;
        let id = "1796727599000000000-1-1"; // named 3601s ago, enqueued 3599s ago
        std::fs::write(
            dir.join("tickets").join(id),
            "priority p0\nenqueued_ns 1796727601000000000\nseat one\n",
        )
        .unwrap();
        let pushed = json!({"ts":"2026-12-08T11:59:59Z", "ticket":id, "seat":"one", "outcome":"pushed", "door_wait_s":3598.0});
        let rows = [
            pushed.clone(),
            pushed,
            json!({"ts":now-30.0,"ticket":"already","outcome":"already","door_wait_s":60.0}),
            json!({"ts":now-30.0,"ticket":"moved","outcome":"moved","door_wait_s":60.0}),
            json!({"ts":now-30.0,"ticket":"ambiguous","outcome":"red","door_wait_s":60.0}),
            json!({"ts":now-30.0,"ticket":"ambiguous","outcome":"error","door_wait_s":60.0}),
            json!({"ts":now-30.0,"outcome":"pushed"}),
            json!({"ts":now-30.0,"ticket":"unknown","outcome":"unrecognized"}),
            json!({"ts":now-30.0,"ticket":"early","outcome":"conflict","early_conflict":true,"door_wait_s":1.0}),
        ];
        let body: String = rows.iter().map(|row| format!("{row}\n")).collect();
        std::fs::write(dir.join("land_runs.jsonl"), body).unwrap();
        let doc =
            queue_metrics_json(&collect_queue_metrics(&dir, now, DEFAULT_MAX_RUNS_BYTES).unwrap());
        assert_eq!(doc["admission_grade"], false);
        assert_eq!(doc["coverage"], "partial");
        assert_eq!(doc["visible_depth"], 1);
        assert_eq!(doc["corrupt_lines"], 2);
        assert_eq!(doc["duplicate_rows"], 2);
        assert_eq!(doc["ambiguous_tickets"], 1);
        let w = &doc["windows"][0];
        assert_eq!(w["observed_arrivals"], 3);
        assert_eq!(w["observed_terminal"], 3);
        assert_eq!(w["pushed"], 1);
        assert_eq!(w["already"], 1);
        assert_eq!(w["moved"], 1);
        assert_eq!(w["conflict"], 0);
        assert_eq!(w["observed_net_per_h"], 0.0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn separates_missing_and_partial_history_and_requires_a_newline() {
        let dir = scratch("history-coverage");
        let path = dir.join("land_runs.jsonl");
        let now = 1_796_731_200.0;
        let get = |max| queue_metrics_json(&collect_queue_metrics(&dir, now, max).unwrap());
        let line =
            json!({"ts":now-10.0,"ticket":"one","outcome":"red","door_wait_s":10.0}).to_string();
        std::fs::write(&path, &line).unwrap();
        let incomplete = get(DEFAULT_MAX_RUNS_BYTES);
        assert_eq!(incomplete["windows"][0]["red"], 0);
        assert_eq!(incomplete["incomplete_final_line"], true);
        assert_eq!(incomplete["coverage"], "unavailable");
        std::fs::write(&path, format!("discarded prefix\n{line}\n")).unwrap();
        let aligned = get(line.len() as u64 + 1);
        assert_eq!(aligned["truncated"], true);
        assert_eq!(aligned["coverage"], "partial");
        assert_eq!(aligned["windows"][0]["red"], 1);
        let cut = get(line.len() as u64);
        assert_eq!(cut["coverage"], "unavailable");
        assert_eq!(cut["windows"][0]["red"], 0);
        std::fs::remove_file(&path).unwrap();
        let missing = get(DEFAULT_MAX_RUNS_BYTES);
        assert_eq!(missing["coverage"], "unavailable");
        assert_eq!(missing["windows"][0]["observed_net_per_h"], Value::Null);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn projection_query_serves_text_and_json_over_bones() {
        let dir = scratch("proj");
        let state = dir.join("bones");
        std::fs::create_dir_all(&state).unwrap();
        let bones = Bones::start(&state).unwrap();
        mount_projection(&bones).unwrap();
        let args = vec![
            "q".into(),
            PROJECTION.into(),
            "--queue-dir".into(),
            dir.to_string_lossy().into_owned(),
        ];
        let out = bones.cli(&args);
        assert_eq!(out.rc, 0, "text query failed: {:?}", out.lines);
        assert!(
            out.lines[0].contains("visible_depth=0"),
            "unexpected output: {:?}",
            out.lines
        );
        let mut json_args = args;
        json_args.push("--json".into());
        let jout = bones.cli(&json_args);
        assert_eq!(jout.rc, 0);
        let parsed: Value = serde_json::from_str(&jout.lines[0]).unwrap();
        assert_eq!(parsed["visible_depth"], 0);
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stack_reading_computes_24h_pushed_p50_and_fails_closed_when_unavailable() {
        let dir = scratch("p50");
        let now_s: f64 = 1_796_731_200.0;
        // Missing land_runs.jsonl -> coverage unavailable -> p50_24h is None (UNMEASURED).
        let missing = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(stack_reading(&missing).p50_24h, None);

        // Pushed rows in 24h: waits 10m (600s), 30m (1800s), 90m (5400s), plus one without door_wait_s.
        // Non-pushed (red, 7200s) and >24h pushed (10800s) must be excluded.
        let rows = [
            json!({"ts": now_s - 600.0, "ticket": "t1", "outcome": "pushed", "door_wait_s": 600.0}),
            json!({"ts": now_s - 1200.0, "ticket": "t2", "outcome": "pushed", "door_wait_s": 1800.0}),
            json!({"ts": now_s - 1800.0, "ticket": "t3", "outcome": "pushed", "door_wait_s": 5400.0}),
            json!({"ts": now_s - 2400.0, "ticket": "t4", "outcome": "pushed"}),
            json!({"ts": now_s - 300.0, "ticket": "t5", "outcome": "red", "door_wait_s": 7200.0}),
            json!({"ts": now_s - 90_000.0, "ticket": "t6", "outcome": "pushed", "door_wait_s": 10_800.0}),
        ];
        let body: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("land_runs.jsonl"), body).unwrap();
        let m = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        let sr = stack_reading(&m);
        let p50 = sr.p50_24h.expect("partial history produces LandP50");
        assert_eq!(p50.total, 4);
        assert_eq!(p50.known, 3);
        assert!((p50.p50_min.unwrap() - 30.0).abs() < 1e-6, "{p50:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pregate_green_counts_last_valid_stamp_and_projects_to_stack_reading() {
        let dir = scratch("pregate-green");
        let now_s: f64 = 1_796_731_200.0;
        let gate_id = "0".repeat(63) + "1";
        let gate_id2 = "0".repeat(63) + "2";
        let t1_ns: u64 = ((now_s - 900.0) as u64) * 1_000_000_000;
        let t2_ns: u64 = ((now_s - 300.0) as u64) * 1_000_000_000;
        let t3_ns: u64 = ((now_s - 600.0) as u64) * 1_000_000_000;

        // 1. Valid pregate green with job/node payload -> counted (age 900s).
        std::fs::write(
            dir.join(format!("tickets/{t1_ns}-1-1")),
            format!(
                "tip a\npriority p0\nenqueued_ns {t1_ns}\nseat neon\npregate green job_123 host1 base=deadbeef gate={gate_id}\n"
            ),
        )
        .unwrap();
        // 2. Red overridden by later valid green -> counted (age 300s).
        std::fs::write(
            dir.join(format!("tickets/{t2_ns}-1-2")),
            format!(
                "tip b\npriority normal\nenqueued_ns {t2_ns}\nseat codex\npregate red base=deadbeef gate={gate_id}\npregate green base=abcd1234 gate={gate_id2}\n"
            ),
        )
        .unwrap();
        // 3. Green overridden by later red -> NOT counted.
        std::fs::write(
            dir.join(format!("tickets/{t3_ns}-1-3")),
            format!(
                "tip c\npriority normal\nenqueued_ns {t3_ns}\npregate green base=deadbeef gate={gate_id}\npregate red base=deadbeef gate={gate_id}\n"
            ),
        )
        .unwrap();
        // 4. Malformed pregate green missing base=/gate= -> NOT counted.
        std::fs::write(
            dir.join(format!("tickets/{t3_ns}-1-4")),
            format!("tip d\nenqueued_ns {t3_ns}\npregate green\n"),
        )
        .unwrap();
        // 5. Malformed non-hex base= -> NOT counted.
        std::fs::write(
            dir.join(format!("tickets/{t3_ns}-1-5")),
            format!("tip e\nenqueued_ns {t3_ns}\npregate green base=nothex! gate={gate_id}\n"),
        )
        .unwrap();
        // 6. Green followed by bare/empty trailing pregate line -> NOT counted.
        std::fs::write(
            dir.join(format!("tickets/{t3_ns}-1-6")),
            format!("tip f\nenqueued_ns {t3_ns}\npregate green base=deadbeef gate={gate_id}\npregate \n"),
        )
        .unwrap();
        // 7. Unstamped ticket -> NOT counted.
        std::fs::write(
            dir.join(format!("tickets/{t3_ns}-1-7")),
            format!("tip g\nenqueued_ns {t3_ns}\n"),
        )
        .unwrap();
        // Hidden staging file with green stamp -> ignored.
        std::fs::write(
            dir.join("tickets/.staging"),
            format!("tip h\nenqueued_ns {t1_ns}\npregate green base=deadbeef gate={gate_id}\n"),
        )
        .unwrap();

        let m = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m.visible_depth, Some(7));
        assert_eq!(m.pregate_green, 2);
        assert!(
            (m.pregate_green_oldest_s.expect("oldest green age") - 900.0).abs() < 1.0,
            "{:?}",
            m.pregate_green_oldest_s
        );
        let sr = stack_reading(&m);
        assert_eq!(sr.tickets, Some(7));
        assert_eq!(sr.qualified_not_pushed, Some(2));
        let doc = queue_metrics_json(&m);
        assert_eq!(doc["pregate_green"], 2);
        assert!(format_queue_metrics(&m)[0].contains("pregate_green=2"));

        // A green ticket without enqueued_ns fails closed on pregate_green_oldest_s (None) while keeping the count.
        std::fs::write(
            dir.join("tickets/no-enq"),
            format!("tip i\npregate green base=deadbeef gate={gate_id}\n"),
        )
        .unwrap();
        let m_unknown_age = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m_unknown_age.pregate_green, 3);
        assert_eq!(m_unknown_age.pregate_green_oldest_s, None);
        assert_eq!(stack_reading(&m_unknown_age).qualified_not_pushed, Some(3));

        // Absent tickets dir fails closed: qualified_not_pushed is None (UNMEASURED).
        std::fs::remove_dir_all(dir.join("tickets")).unwrap();
        let m_missing = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m_missing.visible_depth, None);
        assert_eq!(m_missing.pregate_green, 0);
        assert_eq!(m_missing.pregate_green_oldest_s, None);
        assert_eq!(stack_reading(&m_missing).qualified_not_pushed, None);
        assert_eq!(queue_metrics_json(&m_missing)["pregate_green"], Value::Null);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit_at(repo: &Path, msg: &str, at: i64) -> String {
        let date = format!("@{at} +0000");
        let out = Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .args([
                "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false",
                "commit", "-q", "--allow-empty", "-m", msg,
            ])
            .output()
            .expect("git commit runs");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        git(repo, &["rev-parse", "HEAD"])
    }

    /// With no pushed row in land_runs, "since last land" reads the main head's commit time, not staleness.
    #[test]
    fn stale_on_main_tickets_leave_the_wait_and_main_head_reads_last_land() {
        let dir = scratch("stale-on-main");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let now_s: f64 = 1_796_731_200.0;
        let now_i = now_s as i64;
        commit_at(&repo, "base", now_i - 7 * 3600);
        let landed = commit_at(&repo, "landed tip", now_i - 600);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &landed]);
        git(&repo, &["checkout", "-q", "-b", "side", "HEAD~1"]);
        let waiting_tip = commit_at(&repo, "waiting tip", now_i - 1800);
        git(&repo, &["checkout", "-q", "main"]);

        let stale_enq: u64 = ((now_s - 5.0 * 3600.0) as u64) * 1_000_000_000;
        let wait_enq: u64 = ((now_s - 1800.0) as u64) * 1_000_000_000;
        let old_enq: u64 = ((now_s - 5.0 * 3600.0) as u64) * 1_000_000_000;
        // (a) the landed tip: stale, its 5h age must not read as a wait.
        std::fs::write(
            dir.join(format!("tickets/{stale_enq}-1-1")),
            format!("tip {landed}\npriority p0\nenqueued_ns {stale_enq}\nseat neon\n"),
        )
        .unwrap();
        // (b) a real wait off main: 30m.
        std::fs::write(
            dir.join(format!("tickets/{wait_enq}-1-2")),
            format!("tip {waiting_tip}\npriority normal\nenqueued_ns {wait_enq}\nseat codex\n"),
        )
        .unwrap();
        // (b) a ticket whose tip is no object id still counts, and its 5h reads RED-past-bar, never dropped.
        std::fs::write(
            dir.join(format!("tickets/{old_enq}-1-3")),
            format!("tip not-an-object-id\npriority p0\nenqueued_ns {old_enq}\nseat neon\n"),
        )
        .unwrap();
        // No pushed RESULT row: the break-glass batch's shape (coverage partial via one red row).
        std::fs::write(
            dir.join("land_runs.jsonl"),
            format!("{}\n", json!({"ts": "2026-12-08T11:00:00Z", "ticket": "x", "seat": "neon", "outcome": "red"})),
        )
        .unwrap();

        let m = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m.visible_depth, Some(3));
        assert_eq!(m.waiting_depth, Some(2), "the stale ticket leaves the wait: {m:?}");
        assert_eq!(m.stale_on_main, 1);
        assert_eq!(m.on_main_unknown, 1, "the unreadable tip is unknown, not stale");
        // (b) the 5h unreadable-tip ticket still sets the oldest wait: the falsifier's RED survives.
        assert!((m.oldest_wait_s.unwrap() - 5.0 * 3600.0).abs() < 1.0, "{:?}", m.oldest_wait_s);
        // The visible sample still sees all three tickets and their oldest age.
        assert!((m.oldest_visible_ticket_age_s.unwrap() - 5.0 * 3600.0).abs() < 1.0);
        // (c) no pushed row, but main's head committed 10m ago: last land reads that, not staleness.
        assert_eq!(m.main_head_s, Some(now_s - 600.0));
        let reading = stack_reading(&m);
        assert_eq!(reading.tickets, Some(2));
        assert_eq!(reading.last_push_s, Some(now_s - 600.0), "{reading:?}");
        assert!(reading.source.contains("already on main"), "{reading:?}");
        assert!(reading.source.contains("on-main unknown"), "{reading:?}");
        assert!(reading.source.contains("refs/remotes/origin/main"), "{reading:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The falsifier (d): a repo that does not read (or none named) keeps the RESULT-row fallback and says so —
    /// every ticket counts as waiting and the last pushed row alone dates the last land.
    #[test]
    fn unreadable_git_falls_back_to_result_rows_and_says_so() {
        let dir = scratch("git-unreadable");
        let now_s: f64 = 1_796_731_200.0;
        let enq: u64 = ((now_s - 600.0) as u64) * 1_000_000_000;
        std::fs::write(
            dir.join(format!("tickets/{enq}-1-1")),
            format!("tip {}\nenqueued_ns {enq}\n", "a".repeat(40)),
        )
        .unwrap();
        let pushed_ts = parse_rfc3339_utc("2026-12-08T11:40:00Z").unwrap();
        std::fs::write(
            dir.join("land_runs.jsonl"),
            format!("{}\n", json!({"ts": "2026-12-08T11:40:00Z", "ticket": "x", "seat": "neon", "outcome": "pushed"})),
        )
        .unwrap();

        // A path that is no git checkout: the read fails, the rows still answer.
        let not_a_repo = dir.join("not-a-repo");
        std::fs::create_dir_all(&not_a_repo).unwrap();
        let m = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&not_a_repo)).unwrap();
        assert_eq!(m.waiting_depth, Some(1));
        assert_eq!(m.on_main_unknown, 1);
        assert_eq!(m.main_head_s, None);
        assert!(m.git_error.is_some(), "{m:?}");
        let reading = stack_reading(&m);
        assert_eq!(reading.last_push_s, Some(pushed_ts), "{reading:?}");
        assert!(reading.source.contains("git unread"), "{reading:?}");
        assert!(reading.source.contains("every ticket counts as waiting"), "{reading:?}");

        // No repo named at all (fleet q land-queue): same fallback, no git error claimed.
        let m2 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m2.git_error, None);
        assert_eq!(stack_reading(&m2).last_push_s, Some(pushed_ts));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `read_main` must read `refs/remotes/origin/main` only and never fall back to local `refs/heads/main`,
    /// which could report an unpushed local commit as a pushed land or drop waiting tickets as stale.
    #[test]
    fn read_main_rejects_repo_with_only_local_main_and_no_origin_main() {
        let dir = scratch("local-main-only");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let now_s: f64 = 1_796_731_200.0;
        let now_i = now_s as i64;
        commit_at(&repo, "base", now_i - 3600);
        let local_tip = commit_at(&repo, "unpushed local main", now_i - 300);

        let err = read_main(&repo)
            .err()
            .expect("read_main must reject a repo with only refs/heads/main");
        assert!(err.contains("refs/remotes/origin/main"), "unexpected error: {err}");

        let enq: u64 = ((now_s - 1800.0) as u64) * 1_000_000_000;
        std::fs::write(
            dir.join(format!("tickets/{enq}-1-1")),
            format!("tip {local_tip}\npriority normal\nenqueued_ns {enq}\nseat neon\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("land_runs.jsonl"),
            format!("{}\n", json!({"ts": "2026-12-08T11:00:00Z", "ticket": "x", "seat": "neon", "outcome": "red"})),
        )
        .unwrap();

        let m = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m.main_head_s, None, "must not read local refs/heads/main time: {m:?}");
        assert_eq!(m.main_ref, None);
        assert!(
            m.git_error.as_deref().is_some_and(|e| e.contains("refs/remotes/origin/main")),
            "expected origin/main error: {:?}",
            m.git_error
        );
        assert_eq!(m.waiting_depth, Some(1), "ticket on unpushed local main must stay waiting");
        assert_eq!(m.stale_on_main, 0);
        assert_eq!(m.on_main_unknown, 1);
        let reading = stack_reading(&m);
        assert_eq!(reading.last_push_s, None, "must not treat local main head as a push: {reading:?}");
        assert!(reading.source.contains("git unread"), "{reading:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .expect("/proc/thread-self/io readable")
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    fn seed_many_commits_repo(repo: &Path, count: usize, head_ts: i64) -> String {
        use std::io::Write as _;
        std::fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-q", "-b", "main"]);
        let mut child = Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("git fast-import spawns");
        {
            let mut stdin = std::io::BufWriter::new(child.stdin.take().unwrap());
            let start_ts = head_ts - (count as i64 - 1);
            for i in 1..=count {
                let ts = start_ts + (i as i64 - 1);
                writeln!(stdin, "commit refs/heads/main").unwrap();
                writeln!(stdin, "mark :{i}").unwrap();
                writeln!(stdin, "committer t <t@t> {ts} +0000").unwrap();
                writeln!(stdin, "data 1\nx").unwrap();
                if i > 1 {
                    writeln!(stdin, "from :{}", i - 1).unwrap();
                }
            }
            writeln!(stdin, "done").unwrap();
            stdin.flush().unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "fast-import failed: {}", String::from_utf8_lossy(&out.stderr));
        let tip = git(repo, &["rev-parse", "refs/heads/main"]);
        git(repo, &["update-ref", "refs/remotes/origin/main", &tip]);
        tip
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn steady_state_collect_avoids_rereading_runs_and_respawning_git() {
        use std::io::Write as _;
        let dir = scratch("steady-state-cache");
        let repo = dir.join("repo");
        let now_s: f64 = 1_796_731_200.0;
        let head_ts = (now_s - 600.0) as i64;
        let _tip = seed_many_commits_repo(&repo, 2_000, head_ts);

        // Seed ~1.5 MiB land_runs.jsonl (3,000 rows).
        let runs_path = dir.join("land_runs.jsonl");
        let pad = "d".repeat(400);
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&runs_path).unwrap());
            for i in 0..3_000usize {
                let ts = now_s - 300.0 + (i as f64) * 0.05;
                let row = json!({
                    "ts": ts,
                    "ticket": format!("t-{i:05}"),
                    "seat": "neon",
                    "outcome": "pushed",
                    "door_wait_s": 10.0,
                    "detail": pad,
                });
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let file_len = std::fs::metadata(&runs_path).unwrap().len();
        assert!(file_len > 1_200_000, "expected >1.2 MiB runs file, got {file_len}");

        // Cold call populates caches.
        let m0 = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m0.windows[0].counts.pushed, 3_000);
        assert_eq!(m0.main_head_s, Some(head_ts as f64));

        // 5 steady-state warm calls on unchanged land_runs.jsonl + unchanged repo must not re-read full file or re-spawn rev-list.
        let r0 = thread_rchar();
        for _ in 0..5 {
            let m = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
            assert_eq!(m.windows[0].counts.pushed, 3_000);
            assert_eq!(m.main_head_s, Some(head_ts as f64));
        }
        let warm_rchar = thread_rchar().saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "5 steady-state warm calls should read < 64 KiB, got {warm_rchar} B (file_len={file_len})"
        );

        // Appending 1 row must read only the delta, not the whole 1.5 MiB file.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&runs_path).unwrap();
            let row = json!({
                "ts": now_s - 5.0,
                "ticket": "t-append-1",
                "seat": "neon",
                "outcome": "pushed",
                "door_wait_s": 5.0,
            });
            writeln!(f, "{row}").unwrap();
            f.flush().unwrap();
        }
        let r1 = thread_rchar();
        let m_app = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        let append_rchar = thread_rchar().saturating_sub(r1);
        assert_eq!(m_app.windows[0].counts.pushed, 3_001);
        assert!(
            append_rchar < 64 * 1024,
            "single-row append should read < 64 KiB delta, got {append_rchar} B (file_len={file_len})"
        );

        // Separate dir + 2,000-commit repo with empty tickets/ and tiny land_runs.jsonl:
        // cold call must NOT run git rev-list (~82 KiB stdout), and warm calls with a ticket must cache ancestors.
        let dir2 = scratch("steady-state-git");
        let repo2 = dir2.join("repo");
        let tip2 = seed_many_commits_repo(&repo2, 2_000, head_ts);
        std::fs::write(
            dir2.join("land_runs.jsonl"),
            format!("{}\n", json!({"ts": now_s - 10.0, "ticket": "t1", "seat": "neon", "outcome": "pushed"})),
        )
        .unwrap();

        let r2 = thread_rchar();
        let m_empty = collect_queue_metrics_in(&dir2, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo2)).unwrap();
        let cold_empty_rchar = thread_rchar().saturating_sub(r2);
        assert_eq!(m_empty.main_head_s, Some(head_ts as f64));
        assert_eq!(m_empty.waiting_depth, Some(0));
        assert!(
            cold_empty_rchar < 24 * 1024,
            "cold collect with 0 tickets must skip git rev-list (< 24 KiB rchar), got {cold_empty_rchar} B"
        );

        // Now add 1 visible ticket with an OID tip on main: first call builds ancestors, next 5 warm calls hit cache.
        let enq_ns: u64 = ((now_s - 120.0) as u64) * 1_000_000_000;
        std::fs::write(
            dir2.join(format!("tickets/{enq_ns}-1-1")),
            format!("tip {tip2}\npriority normal\nenqueued_ns {enq_ns}\nseat neon\n"),
        )
        .unwrap();
        let m_t1 = collect_queue_metrics_in(&dir2, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo2)).unwrap();
        assert_eq!(m_t1.stale_on_main, 1);
        assert_eq!(m_t1.waiting_depth, Some(0));

        let r3 = thread_rchar();
        for _ in 0..5 {
            let m = collect_queue_metrics_in(&dir2, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo2)).unwrap();
            assert_eq!(m.stale_on_main, 1);
            assert_eq!(m.waiting_depth, Some(0));
        }
        let warm_ticket_rchar = thread_rchar().saturating_sub(r3);
        assert!(
            warm_ticket_rchar < 24 * 1024,
            "5 warm calls with 1 ticket must hit main ancestor cache (< 24 KiB rchar), got {warm_ticket_rchar} B"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn runs_cache_handles_append_incomplete_line_rewrite_rotation_truncation_symlink_and_cap() {
        use std::io::Write as _;
        let dir = scratch("runs-cache-edges");
        let runs_path = dir.join("land_runs.jsonl");
        let now_s: f64 = 1_796_731_200.0;

        // 1. Empty file -> partial coverage, 0 rows.
        std::fs::write(&runs_path, "").unwrap();
        let m0 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m0.coverage, Coverage::Partial);
        assert_eq!(m0.windows[0].counts.terminal, 0);
        assert!(!m0.incomplete_final_line);

        // 2. Append incomplete line (no trailing newline) -> unavailable, incomplete_final_line=true.
        let r1 = json!({"ts": now_s - 60.0, "ticket": "t1", "seat": "neon", "outcome": "pushed"}).to_string();
        let split = r1.len() / 2;
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&runs_path).unwrap();
            f.write_all(&r1.as_bytes()[..split]).unwrap();
        }
        let m1 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m1.coverage, Coverage::Unavailable);
        assert!(m1.incomplete_final_line);
        assert_eq!(m1.windows[0].counts.pushed, 0);

        // 3. Complete that trailing line -> parsed cleanly via incremental delta.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&runs_path).unwrap();
            f.write_all(&r1.as_bytes()[split..]).unwrap();
            f.write_all(b"\n").unwrap();
        }
        let m2 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m2.coverage, Coverage::Partial);
        assert!(!m2.incomplete_final_line);
        assert_eq!(m2.windows[0].counts.pushed, 1);

        // 4. Append a contradictory row for t1 -> becomes ambiguous and drops coverage back to Unavailable.
        let r1_conflict = json!({"ts": now_s - 50.0, "ticket": "t1", "seat": "neon", "outcome": "red"}).to_string();
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&runs_path).unwrap();
            writeln!(f, "{r1_conflict}").unwrap();
        }
        let m3 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m3.duplicate_rows, 1);
        assert_eq!(m3.ambiguous_tickets, 1);
        assert_eq!(m3.coverage, Coverage::Unavailable);
        assert_eq!(m3.windows[0].counts.pushed, 0);

        // 5. Append a valid new row t2 -> coverage becomes Partial again.
        let r2 = json!({"ts": now_s - 40.0, "ticket": "t2", "seat": "codex", "outcome": "pushed"}).to_string();
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&runs_path).unwrap();
            writeln!(f, "{r2}").unwrap();
        }
        let m4 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m4.coverage, Coverage::Partial);
        assert_eq!(m4.windows[0].counts.pushed, 1);

        // 6. In-place rewrite (same inode, longer file, altered prefix before offset) -> tail probe fails closed -> full re-read!
        let r3 = json!({"ts": now_s - 30.0, "ticket": "t3", "seat": "neon", "outcome": "already"}).to_string();
        let r4 = json!({"ts": now_s - 20.0, "ticket": "t4", "seat": "neon", "outcome": "already"}).to_string();
        let r5 = json!({"ts": now_s - 10.0, "ticket": "t5", "seat": "neon", "outcome": "already", "detail": "longer-rewrite-payload-to-exceed-prior-len"}).to_string();
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&runs_path).unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            writeln!(f, "{r3}").unwrap();
            writeln!(f, "{r4}").unwrap();
            writeln!(f, "{r5}").unwrap();
            f.flush().unwrap();
        }
        let m5 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m5.windows[0].counts.already, 3, "tail probe mismatch must trigger full re-read");
        assert_eq!(m5.windows[0].counts.pushed, 0);
        assert_eq!(m5.ambiguous_tickets, 0);

        // 7. Truncation / shrink -> full re-read.
        std::fs::write(&runs_path, format!("{r2}\n")).unwrap();
        let m6 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m6.windows[0].counts.pushed, 1);
        assert_eq!(m6.windows[0].counts.already, 0);

        // 8. Rotation (atomic rename -> new inode) -> full re-read.
        let rotated = dir.join("land_runs.jsonl.new");
        std::fs::write(&rotated, format!("{r3}\n{r4}\n")).unwrap();
        std::fs::rename(&rotated, &runs_path).unwrap();
        let m7 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m7.windows[0].counts.already, 2);
        assert_eq!(m7.windows[0].counts.pushed, 0);

        // 9. Symlink replacement -> fail closed & evict cache.
        let target = dir.join("real_target.jsonl");
        std::fs::rename(&runs_path, &target).unwrap();
        symlink(&target, &runs_path).unwrap();
        assert!(collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).is_err());
        std::fs::remove_file(&runs_path).unwrap();

        // 10. Missing file -> Unavailable.
        let m8 = collect_queue_metrics(&dir, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
        assert_eq!(m8.coverage, Coverage::Unavailable);

        // 11. LRU eviction respects RUNS_CACHE_CAP.
        let mut extra_dirs = Vec::new();
        for i in 0..(RUNS_CACHE_CAP + 4) {
            let d = scratch(&format!("runs-lru-{i}"));
            std::fs::write(d.join("land_runs.jsonl"), format!("{r2}\n")).unwrap();
            let _ = collect_queue_metrics(&d, now_s, DEFAULT_MAX_RUNS_BYTES).unwrap();
            extra_dirs.push(d);
        }
        let cached_len = runs_cache().lock().unwrap_or_else(|e| e.into_inner()).entries.len();
        assert!(
            cached_len <= RUNS_CACHE_CAP,
            "runs cache must stay bounded by {RUNS_CACHE_CAP}, got {cached_len}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        for d in extra_dirs {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn main_cache_skips_revlist_without_oid_tickets_memoizes_and_invalidates_on_move_and_pack() {
        let dir = scratch("main-cache-edges");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let now_s: f64 = 1_796_731_200.0;
        let now_i = now_s as i64;
        let c1 = commit_at(&repo, "base", now_i - 3600);
        let c2 = commit_at(&repo, "head-1", now_i - 600);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &c2]);
        std::fs::write(
            dir.join("land_runs.jsonl"),
            format!("{}\n", json!({"ts": now_s - 10.0, "ticket": "x", "seat": "neon", "outcome": "pushed"})),
        )
        .unwrap();

        let take_counts = || {
            let logs = TEST_GIT_LOG_CALLS.with(|c| c.replace(0));
            let revs = TEST_GIT_REVLIST_CALLS.with(|c| c.replace(0));
            (logs, revs)
        };
        let _ = take_counts();

        // 1. Cold with empty tickets/: 1 git log, 0 git rev-list.
        let m1 = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m1.main_head_s, Some((now_i - 600) as f64));
        assert_eq!(take_counts(), (1, 0), "empty tickets/ must run 1 git log and 0 rev-list");

        // 2. 5 warm calls with empty tickets/: 0 git spawns total.
        for _ in 0..5 {
            let m = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
            assert_eq!(m.main_head_s, Some((now_i - 600) as f64));
        }
        assert_eq!(take_counts(), (0, 0), "warm calls on unchanged origin/main must spawn 0 git");

        // 3. Ticket with non-OID tip: still 0 git log and 0 git rev-list!
        let enq_ns: u64 = ((now_s - 300.0) as u64) * 1_000_000_000;
        std::fs::write(
            dir.join(format!("tickets/{enq_ns}-1-1")),
            format!("tip not-an-oid\nenqueued_ns {enq_ns}\nseat neon\n"),
        )
        .unwrap();
        let m_non_oid = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m_non_oid.on_main_unknown, 1);
        assert_eq!(m_non_oid.waiting_depth, Some(1));
        assert_eq!(take_counts(), (0, 0), "non-OID ticket must not spawn git rev-list");

        // 4. Ticket with valid OID tip on main: head_s already cached (0 git log), 1 git rev-list.
        std::fs::write(
            dir.join(format!("tickets/{enq_ns}-1-2")),
            format!("tip {c1}\nenqueued_ns {enq_ns}\nseat neon\n"),
        )
        .unwrap();
        let m_oid = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m_oid.stale_on_main, 1);
        assert_eq!(m_oid.waiting_depth, Some(1));
        assert_eq!(take_counts(), (0, 1), "first OID ticket must reuse cached head_s and run 1 rev-list");

        // 5. 5 warm calls with OID ticket: 0 git spawns.
        for _ in 0..5 {
            let m = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
            assert_eq!(m.stale_on_main, 1);
        }
        assert_eq!(take_counts(), (0, 0), "warm calls with OID ticket must spawn 0 git");

        // 6. Pack refs (loose -> packed-refs, same OID): still 0 git spawns!
        git(&repo, &["pack-refs", "--all"]);
        let m_packed = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m_packed.stale_on_main, 1);
        assert_eq!(m_packed.main_head_s, Some((now_i - 600) as f64));
        assert_eq!(take_counts(), (0, 0), "packed-refs resolution must hit cache with 0 git spawns");

        // 7. Advance refs/remotes/origin/main to a new commit: invalidates and refreshes cleanly.
        let c3 = commit_at(&repo, "head-2", now_i - 120);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &c3]);
        let m_moved = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m_moved.main_head_s, Some((now_i - 120) as f64));
        assert_eq!(m_moved.stale_on_main, 1);
        assert_eq!(take_counts(), (1, 1), "moving origin/main must invalidate and refresh");

        // 8. Delete refs/remotes/origin/main: fails closed with git_error and evicts cache.
        git(&repo, &["update-ref", "-d", "refs/remotes/origin/main"]);
        let m_deleted = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();
        assert_eq!(m_deleted.main_head_s, None);
        assert!(m_deleted.git_error.is_some());
        assert_eq!(m_deleted.waiting_depth, Some(2));
        assert_eq!(m_deleted.stale_on_main, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heap_census_registers_bounded_queue_metrics_caches() {
        let dir = scratch("heap-census");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let now_s: f64 = 1_796_731_200.0;
        let tip = commit_at(&repo, "base", (now_s - 300.0) as i64);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &tip]);
        let enq_ns: u64 = ((now_s - 120.0) as u64) * 1_000_000_000;
        std::fs::write(
            dir.join(format!("tickets/{enq_ns}-1-1")),
            format!("tip {tip}\nenqueued_ns {enq_ns}\nseat neon\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("land_runs.jsonl"),
            format!("{}\n", json!({"ts": now_s - 60.0, "ticket": "t1", "seat": "neon", "outcome": "pushed"})),
        )
        .unwrap();

        let _ = collect_queue_metrics_in(&dir, now_s, DEFAULT_MAX_RUNS_BYTES, Some(&repo)).unwrap();

        let readings = fleetd_infra::heap::registered();
        let runs_r = readings
            .iter()
            .find(|r| r.owner == "gates.land.queue_metrics_runs")
            .expect("gates.land.queue_metrics_runs must be registered in fleetd_infra::heap");
        assert_eq!(runs_r.bound, Some(RUNS_CACHE_CAP));
        assert!(runs_r.entries >= 1 && runs_r.entries <= RUNS_CACHE_CAP, "{runs_r:?}");
        assert!(runs_r.bytes.unwrap_or(0) > 0, "{runs_r:?}");

        let main_r = readings
            .iter()
            .find(|r| r.owner == "gates.land.queue_metrics_main")
            .expect("gates.land.queue_metrics_main must be registered in fleetd_infra::heap");
        assert_eq!(main_r.bound, Some(MAIN_CACHE_CAP));
        assert!(main_r.entries >= 1 && main_r.entries <= MAIN_CACHE_CAP, "{main_r:?}");
        assert!(main_r.bytes.unwrap_or(0) > 0, "{main_r:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn driver_phase_caches_unchanged_logs_dir_and_invalidates_on_append_or_new_log() {
        let dir = scratch("driver-phase-cache");
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let log1 = logs.join("driver.pinned.abcdef012345.1000.log");
        let mut body = "x".repeat(300_000);
        body.push_str("\n2026-12-20T04:00:00Z driving a train of 3\n");
        std::fs::write(&log1, &body).unwrap();

        // Advance thread-local test clock > 2s past writes so stat stamps are settled without
        // mutating process-wide clocks for parallel sibling tests.
        struct ShiftGuard(i128);
        impl Drop for ShiftGuard {
            fn drop(&mut self) {
                TEST_GATE_COSTS_NOW_SHIFT_NS.with(|c| c.set(self.0));
            }
        }
        let prev_shift = TEST_GATE_COSTS_NOW_SHIFT_NS.with(|c| {
            let p = c.get();
            c.set(3_000_000_000);
            p
        });
        let _settled = ShiftGuard(prev_shift);

        // 1. Cold call reads tail and detects "train".
        let b0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        assert_eq!(driver_phase(&dir).as_deref(), Some("train"));
        let cold = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(b0);
        assert!(cold >= 200_000, "cold driver_phase should read tail >= 200 KB, got {cold}");

        // 2. 10 warm calls on unchanged logs dir + file must hit stat cache (~0 bytes read).
        let b1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..10 {
            assert_eq!(driver_phase(&dir).as_deref(), Some("train"));
        }
        let warm = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(b1);
        assert!(
            warm < 16_384,
            "10 warm driver_phase calls must hit stat cache (< 16 KB), got {warm} B (cold 1x={cold} B)"
        );

        // 3. Appending a new phase line to the same log invalidates immediately.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&log1).unwrap();
            writeln!(f, "2026-12-20T04:01:00Z batch bisect step 1").unwrap();
        }
        assert_eq!(driver_phase(&dir).as_deref(), Some("bisect"));

        // 4. Adding a newer driver log invalidates immediately.
        let log2 = logs.join("driver.pinned.abcdef012345.2000.log");
        std::fs::write(&log2, "2026-12-20T04:02:00Z pre-gating ticket 1\n").unwrap();
        let future = std::time::SystemTime::now() + Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&log2)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(future))
            .unwrap();
        assert_eq!(driver_phase(&dir).as_deref(), Some("pre-gate"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
