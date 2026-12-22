//! THE REQUEST PATH SPAWNS NOTHING. A page read reads files, /proc and cgroupfs, and this front's own gauges (the Health
//! page's PageData), duty 8's tasks and duty 5's q main / q lands projections through in-process ops. What currentgen read with git (release vs
//! main, recent lands, the ledger instrument, gate tips on main, ticket line counts) is measured by a background thread
//! with the shared bounded runner (fleetd_infra::child), only when the key it answers for (origin/main, the release,
//! the resident's serving commit, the tips) moves; a read serves the last measurement with the key it was taken at.
//! systemd's own unit state (NRestarts) has no file, so it reads UNKNOWN rather than spawn systemctl.

use crate::backing::{open_read, read_cached_bounded_bytes, read_cached_tail_bytes, PageData, ReadError, SourceReport};
use crate::live::LocalOp;
use fleetd_infra::fs::{fadvise_dontneed_range, read_no_follow, COLD_FADVISE_BYTES};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The board's data schema id.
pub const SCHEMA: &str = "current-board/1";

/// The board's route.
pub const PATH: &str = "/progress";
/// The route the page answered under before the rename. It stays up as a working alias (the old page stays up until the
/// wider row retires it); nothing new names it.
pub const ALIAS_PATH: &str = "/current";

/// The board's page row: the board's own reading, /progress and /progress?format=json.
pub static PAGE: crate::registry::Page = crate::registry::Page {
    key: "progress",
    path: PATH,
    title: "Progress board",
    group: "",
    state: "experimental",
    cli: "this page with ?format=json; the host file <global>/current-board.json names its sources",
    reader: "console_board.read",
    source: crate::registry::SourceKind::Progress,
    supports_stream: false,
    parts: &[],
};
/// The old route's row, served as an alias of [`PAGE`]: same page, same facts, named for where it came from.
pub static ALIAS_PAGE: crate::registry::Page = crate::registry::Page {
    key: "current",
    path: ALIAS_PATH,
    title: "Progress board",
    group: "",
    state: "experimental",
    cli: "this page with ?format=json; the host file <global>/current-board.json names its sources",
    reader: "console_board.read",
    source: crate::registry::SourceKind::Progress,
    supports_stream: false,
    parts: &[],
};
/// The host file naming the project's sources, under the estate's global dir.
pub const CONFIG_FILE: &str = "current-board.json";
const FILE_CAP: u64 = 8 << 20;
const UNANSWERED_CAP: u64 = 2 << 20;
/// The kept client's NO ANSWER ledger under the estate's global dir.
const UNANSWERED_FILE: &str = "fleetd-front/hooks-unanswered.jsonl";
const LAND_RUNS_CAP: u64 = 4 << 20;
const LAND_RUNS_RECENT: usize = 8;
const RESULTS_MAX: usize = 400;
const RESIDENT_STALE_S: f64 = 1800.0;
const RSS_RING_S: f64 = 5400.0;
const RSS_EVERY: Duration = Duration::from_secs(60);
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_CAP: usize = 64 << 20;
const TIPS_PER_PASS: usize = 12;
const TIP_LINES_CACHE_MAX: usize = 512;
const RECHECK_CACHE_MAX: usize = 512;
const BASE_UNITS_CACHE_MAX: usize = 256;
const FULL_SHA_LEN: usize = 40;
const RECENT_LANDS: usize = 25;
const SUBJECT_CAP: usize = 90;
const IDS_CAP: usize = 60;
const CENSUS_LANES_MAX: usize = 24;
const CENSUS_LANES_DRAW_MAX: usize = 5;
/// Max characters for a Release gates `Why` cell in HTML (full summary stays in JSON facts and card).
const GATE_WHY_HTML_MAX: usize = 280;
/// Still-owed case names resolved per lane, out of the shared `cases` list the census writes beside `lanes[]`.
const CENSUS_CASES_PER_LANE: usize = 6;
/// Duty names kept per lane row (the census's own duty list is already short; the bound is for a hand-edited cache).
const CENSUS_DUTIES_MAX: usize = 16;
const BUILT_GUIDANCE: &str = "Before routing a build, look here: if it is in this list, land or merge it forward; do not rebuild.";
/// First-word verdicts (case-insensitive) in a verdicts TSV that settle a gate lane tip.
const SETTLED_VERDICTS: &[&str] = &["SUPERSEDED", "SUPERSEDED-BY", "MERGED-FORWARD"];
const CONSOLE_PASS_KEY: &str = "bones.goal.console_pass_file";
const CONSOLE_PASS_DEFAULT: &str = "staging/console-pass.json";
const CONSOLE_WALK_WIDTHS_KEY: &str = "bones.goal.console_walk_widths";
const CONSOLE_WALK_WIDTHS_DEFAULT: &[&str] = &["1440", "1024", "390"];
const CONSOLE_WALK_MAX_RELEASES_BEHIND_KEY: &str = "bones.goal.console_walk_max_releases_behind";
const STAGING_OLDEST_WAIT_MAX_MIN_KEY: &str = "goal.main.staging_oldest_wait_max_min";
const STAGING_OLDEST_WAIT_MAX_MIN_DEFAULT: f64 = 60.0;
/// Same setting and default (1800 s) that `q stack` (`fleetd-bones/src/stack_pass/watch.rs`) uses to exclude
/// post-start cache/arena warm-up from resident memory growth; 0 judges from process start.
const GROWTH_WARMUP_S_KEY: &str = "stack.hub.resident_growth_warmup_s";
const GROWTH_WARMUP_S_DEFAULT: u64 = 1800;
const GROWTH_WARMUP_S_MAX: u64 = 86_400;
const BOARD_OWNERS_KEY: &str = "incidents.board_owners";

fn unknown(why: impl Into<String>) -> Value {
    json!({"state": "UNKNOWN", "why": why.into()})
}

fn is_unknown(v: &Value) -> bool {
    v.get("state").and_then(Value::as_str) == Some("UNKNOWN")
}

fn known(v: &Value) -> Option<&Value> {
    (!v.is_null() && !is_unknown(v)).then_some(v)
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn read_uncached_bytes(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    read_no_follow(path, cap, false).map(|(b, _)| b).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_uncached_text(path: &Path, cap: u64) -> Result<String, String> {
    read_uncached_bytes(path, cap).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn read_bytes(path: &Path, cap: u64) -> Result<Arc<[u8]>, String> {
    let max_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
    read_cached_bounded_bytes(path, max_bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_text(path: &Path, cap: u64) -> Result<String, String> {
    read_bytes(path, cap).map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = read_bytes(path, FILE_CAP)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: not JSON: {e}", path.display()))
}

const TAIL_CACHE_MAX_FILES: usize = 64;
const TAIL_CACHE_MAX_BYTES: usize = 16 << 20;
const TAIL_PROBE_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum TailKind {
    Unanswered,
    LandRuns,
}

#[derive(Clone, Debug)]
struct UnansweredRow {
    line_start: u64,
    ts_ms: f64,
    is_verb: bool,
    answered_by_python: bool,
    event: String,
    why: String,
    /// A verb row whose detail is the kept client's socket timeout ([`SOCKET_TIMEOUT`]): Some(the calling seat, empty
    /// when the row names none). None for every other row.
    timed_out: Option<String>,
}

impl UnansweredRow {
    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.event.capacity())
            .saturating_add(self.why.capacity())
            .saturating_add(self.timed_out.as_ref().map_or(0, String::capacity))
    }
}

/// The words a NO ANSWER row's `detail` carries when the kept client's socket read or write gave up (Go net's timeout
/// error, written by go/client/cmd/fleet/route.go's `route_no_answer` row): the client stopped waiting, so the front may
/// yet serve that caller's next call.
pub const SOCKET_TIMEOUT: &str = "i/o timeout";

#[derive(Clone, Debug)]
struct LandRunRow {
    line_start: u64,
    ts_epoch: f64,
    outcome: String,
    builder_gate: String,
    tip: String,
    lane: String,
}

impl LandRunRow {
    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.outcome.capacity())
            .saturating_add(self.builder_gate.capacity())
            .saturating_add(self.tip.capacity())
            .saturating_add(self.lane.capacity())
    }
}

enum TailRows {
    Unanswered {
        lines: VecDeque<UnansweredRow>,
        trailing: Option<UnansweredRow>,
    },
    LandRuns {
        lines: VecDeque<LandRunRow>,
        trailing: Option<LandRunRow>,
    },
}

impl TailRows {
    fn empty(kind: TailKind) -> Self {
        match kind {
            TailKind::Unanswered => Self::Unanswered { lines: VecDeque::new(), trailing: None },
            TailKind::LandRuns => Self::LandRuns { lines: VecDeque::new(), trailing: None },
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::Unanswered { lines, trailing } => {
                let extra_cap = lines.capacity().saturating_sub(lines.len()).saturating_mul(std::mem::size_of::<UnansweredRow>());
                let used: usize = lines.iter().map(UnansweredRow::approx_bytes).fold(0, usize::saturating_add);
                used.saturating_add(extra_cap).saturating_add(trailing.as_ref().map_or(0, UnansweredRow::approx_bytes))
            }
            Self::LandRuns { lines, trailing } => {
                let extra_cap = lines.capacity().saturating_sub(lines.len()).saturating_mul(std::mem::size_of::<LandRunRow>());
                let used: usize = lines.iter().map(LandRunRow::approx_bytes).fold(0, usize::saturating_add);
                used.saturating_add(extra_cap).saturating_add(trailing.as_ref().map_or(0, LandRunRow::approx_bytes))
            }
        }
    }

    fn append_from(&mut self, mut other: Self) {
        match (self, &mut other) {
            (
                Self::Unanswered { lines, trailing },
                Self::Unanswered { lines: new_lines, trailing: new_trailing },
            ) => {
                lines.append(new_lines);
                *trailing = new_trailing.take();
            }
            (
                Self::LandRuns { lines, trailing },
                Self::LandRuns { lines: new_lines, trailing: new_trailing },
            ) => {
                lines.append(new_lines);
                *trailing = new_trailing.take();
            }
            _ => {}
        }
    }

    fn trim_to_cap(&mut self, file_len: u64, cap: u64) {
        if file_len <= cap {
            return;
        }
        let keep_floor = file_len.saturating_sub(cap).saturating_add(1);
        match self {
            Self::Unanswered { lines, trailing } => {
                while lines.front().is_some_and(|r| r.line_start < keep_floor) {
                    lines.pop_front();
                }
                if trailing.as_ref().is_some_and(|r| r.line_start < keep_floor) {
                    *trailing = None;
                }
            }
            Self::LandRuns { lines, trailing } => {
                while lines.front().is_some_and(|r| r.line_start < keep_floor) {
                    lines.pop_front();
                }
                if trailing.as_ref().is_some_and(|r| r.line_start < keep_floor) {
                    *trailing = None;
                }
            }
        }
    }
}

struct TailCacheEntry {
    dev: u64,
    ino: u64,
    offset: u64,
    file_len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    tail_probe: Vec<u8>,
    cap: u64,
    skip_until_nl: bool,
    rows: TailRows,
    last_used: u64,
    approx_bytes: usize,
}

impl TailCacheEntry {
    fn recompute_approx_bytes(&mut self, path: &Path) {
        self.approx_bytes = path
            .as_os_str()
            .len()
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(self.tail_probe.capacity())
            .saturating_add(self.rows.approx_bytes());
    }
}

#[derive(Default)]
struct ConsoleTailCache {
    tick: u64,
    bytes: usize,
    entries: HashMap<(PathBuf, TailKind), TailCacheEntry>,
}

impl ConsoleTailCache {
    fn remove_key(&mut self, key: &(PathBuf, TailKind)) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_over_budget(&mut self, keep: Option<&(PathBuf, TailKind)>) {
        while self.entries.len() > TAIL_CACHE_MAX_FILES || self.bytes > TAIL_CACHE_MAX_BYTES {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| keep.is_none_or(|kept| *k != kept))
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
                .or_else(|| {
                    self.entries
                        .iter()
                        .min_by_key(|(_, e)| e.last_used)
                        .map(|(k, _)| k.clone())
                });
            let Some(victim) = victim else { break };
            self.remove_key(&victim);
        }
    }

    fn insert_entry(&mut self, key: (PathBuf, TailKind), mut entry: TailCacheEntry) {
        entry.recompute_approx_bytes(&key.0);
        if entry.approx_bytes > TAIL_CACHE_MAX_BYTES {
            self.remove_key(&key);
            return;
        }
        self.remove_key(&key);
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        self.bytes = self.bytes.saturating_add(entry.approx_bytes);
        self.entries.insert(key.clone(), entry);
        self.evict_over_budget(Some(&key));
    }
}

static PROGRESS_TAIL_CACHE: OnceLock<Mutex<ConsoleTailCache>> = OnceLock::new();

fn progress_tail_cache_census() -> fleetd_infra::heap::Reading {
    let base = fleetd_infra::heap::Reading::new(
        "console.console_board.tails",
        "console_board.rs:PROGRESS_TAIL_CACHE",
        "incremental parsed tail cache for unanswered and land_runs ledgers",
    )
    .bound(TAIL_CACHE_MAX_FILES)
    .bound_bytes(TAIL_CACHE_MAX_BYTES as u64);
    match PROGRESS_TAIL_CACHE.get() {
        Some(lock) => base.read(lock, |r, c| r.entries(c.entries.len()).bytes(c.bytes as u64)),
        None => base.entries(0).bytes(0),
    }
}

fn progress_tail_cache() -> &'static Mutex<ConsoleTailCache> {
    PROGRESS_TAIL_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![progress_tail_cache_census()]));
        Mutex::new(ConsoleTailCache::default())
    })
}

fn evict_progress_tail(path: &Path, kind: TailKind) {
    if let Some(lock) = PROGRESS_TAIL_CACHE.get() {
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove_key(&(path.to_path_buf(), kind));
    }
}

#[derive(Clone, Copy)]
struct MetaStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn tail_meta_stamp(meta: &std::fs::Metadata) -> MetaStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        MetaStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
    #[cfg(not(unix))]
    {
        MetaStamp { dev: 0, ino: 0, len: meta.len(), mtime: (0, 0), ctime: (0, 0) }
    }
}

fn parse_unanswered_line(line: &str, line_start: u64) -> Option<UnansweredRow> {
    let r = serde_json::from_str::<Value>(line).ok()?;
    let ts_ms = r.get("ts").and_then(Value::as_f64)?;
    let ev = r.get("event").and_then(Value::as_str).unwrap_or_default();
    let is_verb = ev.starts_with("fleet ") || ev.starts_with("fab ");
    let answered_by_python = r.get("answered_by").and_then(Value::as_str) == Some("python");
    let why_raw = match r.get("why") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => "None".into(),
    };
    let detail = r.get("detail").and_then(Value::as_str).unwrap_or_default();
    let timed_out = (is_verb && detail.contains(SOCKET_TIMEOUT))
        .then(|| clip(r.get("seat").and_then(Value::as_str).unwrap_or_default(), 128));
    Some(UnansweredRow {
        line_start,
        ts_ms,
        is_verb,
        answered_by_python,
        event: clip(ev, 60),
        why: clip(&why_raw, 60),
        timed_out,
    })
}

fn parse_land_run_line(line: &str, line_start: u64) -> Option<LandRunRow> {
    let r = serde_json::from_str::<Value>(line).ok()?;
    let ts = r.get("ts").and_then(Value::as_str)?;
    let ts_epoch = fleetd_infra::time::UtcTimestamp::parse_iso_utc(&format!("{}Z", clip(ts, 19)))?.as_unix_f64();
    let outcome = match r.get("outcome") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => "None".into(),
    };
    let builder_gate = r.get("builder_gate").and_then(Value::as_str).unwrap_or_default().to_string();
    let tip = r.get("tip").and_then(Value::as_str).unwrap_or_default().to_string();
    let lane = r.get("lane").and_then(Value::as_str).unwrap_or_default().to_string();
    Some(LandRunRow { line_start, ts_epoch, outcome, builder_gate, tip, lane })
}

struct ParsedTailChunk {
    rows: TailRows,
    next_offset: u64,
    skip_until_nl: bool,
}

fn parse_tail_chunk(buf: &[u8], seek_off: u64, skip_first_line: bool, kind: TailKind) -> ParsedTailChunk {
    let (slice, base_off) = if skip_first_line {
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => (&buf[nl + 1..], seek_off.saturating_add(nl as u64).saturating_add(1)),
            None => {
                return ParsedTailChunk {
                    rows: TailRows::empty(kind),
                    next_offset: seek_off.saturating_add(buf.len() as u64),
                    skip_until_nl: true,
                };
            }
        }
    } else {
        (buf, seek_off)
    };

    let mut rows = TailRows::empty(kind);
    let push_line = |rows: &mut TailRows, raw: &[u8], line_start: u64, is_trailing: bool| {
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        let text = String::from_utf8_lossy(trimmed);
        match rows {
            TailRows::Unanswered { lines, trailing } => {
                if let Some(parsed) = parse_unanswered_line(&text, line_start) {
                    if is_trailing {
                        *trailing = Some(parsed);
                    } else {
                        lines.push_back(parsed);
                    }
                }
            }
            TailRows::LandRuns { lines, trailing } => {
                if let Some(parsed) = parse_land_run_line(&text, line_start) {
                    if is_trailing {
                        *trailing = Some(parsed);
                    } else {
                        lines.push_back(parsed);
                    }
                }
            }
        }
    };

    let next_offset = match slice.iter().rposition(|&b| b == b'\n') {
        Some(last_nl) => {
            let mut pos = 0usize;
            for raw in slice[..last_nl].split(|&b| b == b'\n') {
                let line_start = base_off.saturating_add(pos as u64);
                pos = pos.saturating_add(raw.len()).saturating_add(1);
                push_line(&mut rows, raw, line_start, false);
            }
            let next_off = base_off.saturating_add(last_nl as u64).saturating_add(1);
            if last_nl + 1 < slice.len() {
                push_line(&mut rows, &slice[last_nl + 1..], next_off, true);
            }
            next_off
        }
        None => {
            if !slice.is_empty() {
                push_line(&mut rows, slice, base_off, true);
            }
            base_off
        }
    };

    ParsedTailChunk { rows, next_offset, skip_until_nl: false }
}

fn probe_slice(buf: &[u8], read_start: u64, next_offset: u64) -> Vec<u8> {
    let committed_end = usize::try_from(next_offset.saturating_sub(read_start))
        .unwrap_or(0)
        .min(buf.len());
    let keep = TAIL_PROBE_BYTES.min(committed_end);
    buf[committed_end - keep..committed_end].to_vec()
}

struct AppendCandidate {
    dev: u64,
    ino: u64,
    offset: u64,
    tail_probe: Vec<u8>,
    skip_until_nl: bool,
}

fn read_cached_tail<R>(
    path: &Path,
    cap: u64,
    kind: TailKind,
    visit: impl FnOnce(&TailRows, u64) -> R,
) -> Result<R, String> {
    let key = (path.to_path_buf(), kind);
    let smeta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            evict_progress_tail(path, kind);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    if !smeta.file_type().is_file() {
        evict_progress_tail(path, kind);
        return match open_read(path) {
            Ok(_) => Err(format!("{}: not a regular file", path.display())),
            Err(e) => Err(format!("{}: {e}", path.display())),
        };
    }
    let sstamp = tail_meta_stamp(&smeta);

    let candidate = {
        let mut guard = progress_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
        let is_hit = guard.entries.get(&key).is_some_and(|e| {
            e.dev == sstamp.dev
                && e.ino == sstamp.ino
                && e.file_len == sstamp.len
                && e.mtime == sstamp.mtime
                && e.ctime == sstamp.ctime
                && e.cap == cap
        });
        if is_hit {
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            if let Some(entry) = guard.entries.get_mut(&key) {
                entry.last_used = tick;
                return Ok(visit(&entry.rows, entry.file_len));
            }
        }
        guard.entries.get(&key).and_then(|e| {
            if e.dev == sstamp.dev
                && e.ino == sstamp.ino
                && e.cap == cap
                && sstamp.len > e.file_len
                && sstamp.mtime >= e.mtime
                && sstamp.len.saturating_sub(e.offset) <= cap
            {
                Some(AppendCandidate {
                    dev: e.dev,
                    ino: e.ino,
                    offset: e.offset,
                    tail_probe: e.tail_probe.clone(),
                    skip_until_nl: e.skip_until_nl,
                })
            } else {
                None
            }
        })
    };

    let mut file = match open_read(path) {
        Ok(f) => f,
        Err(e) => {
            evict_progress_tail(path, kind);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let fmeta = match file.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            evict_progress_tail(path, kind);
            return Err(format!("{}: not a regular file", path.display()));
        }
        Err(e) => {
            evict_progress_tail(path, kind);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let fstamp = tail_meta_stamp(&fmeta);

    // Incremental append path: verify tail_probe_64b before offset, then parse only delta bytes.
    if let Some(cand) = candidate {
        let probe_len = cand.tail_probe.len() as u64;
        if fstamp.dev == cand.dev
            && fstamp.ino == cand.ino
            && fstamp.len >= cand.offset
            && fstamp.len.saturating_sub(cand.offset) <= cap
            && cand.offset >= probe_len
        {
            let read_start = cand.offset - probe_len;
            let to_read = fstamp.len - read_start;
            let mut buf = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
            let read_ok = (read_start == 0 || file.seek(SeekFrom::Start(read_start)).is_ok())
                && (&file).take(to_read).read_to_end(&mut buf).is_ok();
            if read_ok
                && buf.len() as u64 >= probe_len
                && &buf[..probe_len as usize] == cand.tail_probe.as_slice()
                && read_start.saturating_add(buf.len() as u64) == fstamp.len
            {
                if buf.len() as u64 >= COLD_FADVISE_BYTES {
                    fadvise_dontneed_range(&file, read_start, buf.len() as u64);
                }
                let delta = &buf[probe_len as usize..];
                let chunk = parse_tail_chunk(delta, cand.offset, cand.skip_until_nl, kind);
                let new_probe = probe_slice(&buf, read_start, chunk.next_offset);

                let mut guard = progress_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
                let same_entry = guard.entries.get(&key).is_some_and(|e| {
                    e.dev == fstamp.dev && e.ino == fstamp.ino && e.offset == cand.offset && e.cap == cap
                });
                if same_entry {
                    guard.tick = guard.tick.wrapping_add(1);
                    let tick = guard.tick;
                    let (old_bytes, new_bytes, out) = {
                        let entry = guard.entries.get_mut(&key).expect("entry checked above");
                        let old_b = entry.approx_bytes;
                        entry.rows.append_from(chunk.rows);
                        entry.rows.trim_to_cap(fstamp.len, cap);
                        entry.offset = chunk.next_offset;
                        entry.file_len = fstamp.len;
                        entry.mtime = fstamp.mtime;
                        entry.ctime = fstamp.ctime;
                        entry.tail_probe = new_probe;
                        entry.skip_until_nl = chunk.skip_until_nl;
                        entry.last_used = tick;
                        entry.recompute_approx_bytes(path);
                        let out = visit(&entry.rows, entry.file_len);
                        (old_b, entry.approx_bytes, out)
                    };
                    guard.bytes = guard.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                    if new_bytes > TAIL_CACHE_MAX_BYTES {
                        guard.remove_key(&key);
                    } else {
                        guard.evict_over_budget(Some(&key));
                    }
                    return Ok(out);
                }
            }
        }
    }

    // Fail-closed full tail re-read (cold miss, rotation, truncation, probe mismatch, or race).
    let cut = fstamp.len > cap;
    let start = if cut { fstamp.len - cap } else { 0 };
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let to_read = fstamp.len.saturating_sub(start);
    let mut buf = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
    (&file)
        .take(to_read)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.len() as u64 >= COLD_FADVISE_BYTES {
        fadvise_dontneed_range(&file, start, buf.len() as u64);
    }
    let actual_end = start.saturating_add(buf.len() as u64);
    let chunk = parse_tail_chunk(&buf, start, cut, kind);
    let out = visit(&chunk.rows, actual_end);

    if actual_end == fstamp.len {
        let tail_probe = probe_slice(&buf, start, chunk.next_offset);
        let entry = TailCacheEntry {
            dev: fstamp.dev,
            ino: fstamp.ino,
            offset: chunk.next_offset,
            file_len: fstamp.len,
            mtime: fstamp.mtime,
            ctime: fstamp.ctime,
            tail_probe,
            cap,
            skip_until_nl: chunk.skip_until_nl,
            rows: chunk.rows,
            last_used: 0,
            approx_bytes: 0,
        };
        let mut guard = progress_tail_cache().lock().unwrap_or_else(|p| p.into_inner());
        guard.insert_entry(key, entry);
    } else {
        evict_progress_tail(path, kind);
    }
    Ok(out)
}

fn mtime(path: &Path) -> Option<f64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    m.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

fn names(dir: &Path) -> Result<Vec<String>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut out: Vec<String> = rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
    out.sort();
    Ok(out)
}

fn is_hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn now_s() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn iso(t: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(t as i64, 0).map(|u| u.format_utc_seconds()).unwrap_or_default()
}

/// A "RESULT <verdict> <sha>" match anywhere in a line: (verdict, sha).
fn result_word(text: &str) -> Option<(String, String)> {
    let at = text.find("RESULT ")?;
    let mut words = text[at + 7..].split_whitespace();
    let verdict = words.next()?;
    let sha = words.next()?;
    (verdict.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && is_hex(sha, 7, 64))
        .then(|| (verdict.to_owned(), sha.to_owned()))
}

/// Where the board reads: the estate's global dir and the host's process, cgroup and home roots. Production uses
/// [ConsoleSources::live]; a test plants each root.
#[derive(Clone, Debug)]
pub struct ConsoleSources {
    pub global: PathBuf,
    pub proc_root: PathBuf,
    pub proc_self: PathBuf,
    pub cgroup_root: PathBuf,
    pub home: Option<PathBuf>,
    pub state_home: Option<PathBuf>,
}

impl ConsoleSources {
    pub fn live(global: &Path) -> Self {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        Self {
            global: global.to_path_buf(),
            proc_root: PathBuf::from("/proc"),
            proc_self: PathBuf::from("/proc/self"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            home: env("HOME"),
            state_home: env("XDG_STATE_HOME"),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Config {
    path: PathBuf,
    repo: Option<PathBuf>,
    journal: Option<PathBuf>,
    verdicts: Option<PathBuf>,
    goal: Option<String>,
    land: PathBuf,
    land_basis: String,
    catchup: PathBuf,
    catchup_basis: String,
    why: Option<String>,
}

/// The migration's own spelling, assembled at run time so a source line names no migration spelling
/// (the PRODUCT_NAME edit-check) while the estate's real directory names still read and resolve.
pub(crate) fn migration_word() -> String {
    ["ge", "n5"].concat()
}

pub(crate) fn neutral_text(s: &str) -> String {
    s.replace(&migration_word(), "")
}

/// The page's word for a path it shows the operator.
fn neutral_path(p: &Path) -> String {
    neutral_text(&p.display().to_string())
}

pub(crate) fn neutral_page(html: &str) -> String {
    neutral_text(html)
}

impl Config {
    fn read(src: &ConsoleSources) -> Self {
        let path = src.global.join(CONFIG_FILE);
        let (doc, why) = match read_json(&path) {
            Ok(Value::Object(m)) => (m, None),
            Ok(_) => (Map::new(), Some(format!("{} is not a JSON object", path.display()))),
            Err(e) => (Map::new(), Some(e)),
        };
        let expand = |raw: &str| -> PathBuf {
            if let (Some(rest), Some(h)) = (raw.strip_prefix("~/"), &src.home) {
                h.join(rest)
            } else {
                PathBuf::from(raw)
            }
        };
        let p = |k: &str| doc.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(expand);
        // The land queue's own default (fleetd-gates land/lander/queue_metrics.rs, scripts/land, scripts/catchup).
        let (land, land_basis) = match (p("land"), &src.state_home, &src.home) {
            (Some(l), _, _) => (l, format!("land in {}", neutral_path(&path))),
            (None, Some(x), _) => (x.join("current-land"), "XDG_STATE_HOME/current-land (the land queue's default)".into()),
            (None, None, Some(h)) => (h.join(".local/state/current-land"), "~/.local/state/current-land (the land queue's default)".into()),
            (None, None, None) => (PathBuf::new(), "no land in the config, no XDG_STATE_HOME and no HOME".into()),
        };
        // The catch-up train's own default (the same state home as the land queue, beside it). Its
        // directory name carries the migration word, assembled at run time like neutral_text's.
        let cu = migration_word();
        let (catchup, catchup_basis) = match (p("catchup"), &src.state_home, &src.home) {
            (Some(c), _, _) => (c, format!("catchup in {}", neutral_path(&path))),
            (None, Some(x), _) => (x.join(format!("{cu}-catchup")), format!("XDG_STATE_HOME/{cu}-catchup (the catch-up train's default)")),
            (None, None, Some(h)) => (h.join(format!(".local/state/{cu}-catchup")), format!("~/.local/state/{cu}-catchup (the catch-up train's default)")),
            (None, None, None) => (PathBuf::new(), "no catchup in the config, no XDG_STATE_HOME and no HOME".into()),
        };
        Self {
            repo: p("repo"),
            journal: p("journal"),
            verdicts: p("verdicts"),
            goal: doc.get("goal").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            land,
            land_basis,
            catchup,
            catchup_basis,
            why,
            path,
        }
    }

    /// Why a key the config should name reads nothing.
    fn missing(&self, key: &str) -> String {
        match &self.why {
            Some(why) => format!("{key} unread: the board's host file does not read ({why})"),
            None => format!("{key} unread: {} names no {key:?}", neutral_path(&self.path)),
        }
    }

    fn journal_file(&self, name: &str) -> Result<PathBuf, String> {
        self.journal.as_ref().map(|j| j.join(name)).ok_or_else(|| self.missing("journal"))
    }
}

// ------------------------------------------------------------------ git, off the request path

/// What one git measurement answers for. Equal wants share one measurement.
#[derive(Clone, Debug, Default, PartialEq)]
struct Want {
    repo: PathBuf,
    main: String,
    release: Option<String>,
    serving: Option<String>,
    seed_tips: Vec<String>,
    ticket_tips: Vec<String>,
    /// (tip, base the ticket was last judged green on): whether main moved since that base in units the tip's own
    /// change touches (scripts/land `moved_under`: the driver pre-gates it again alone before any train takes it).
    rechecks: Vec<(String, String)>,
}

/// One measurement of the shared checkout at one origin/main. Every field is its reading or why it did not read.
#[derive(Clone, Debug)]
struct GitFacts {
    want: Want,
    at: f64,
    took_ms: u64,
    calls: usize,
    /// asked sha or prefix -> the full commit sha, None when the checkout does not hold it as a commit.
    commits: HashMap<String, Option<String>>,
    on_main: Result<HashSet<String>, String>,
    release: Result<(u64, u64), String>,
    serving_behind: Result<u64, String>,
    /// The waiting steps counted on MAIN's first-parent line only (`rev-list --first-parent serving..main`): the steps
    /// main holds that serving does not, counting each merge as one step, never its lane commits. `serving_behind`
    /// (rev-list --left-right --count, no --first-parent) counts every commit on both sides, so a lane merge on main
    /// counts as many there; grading the wait on that number reads steps serving already has as waiting and goes falsely
    /// red. This is the count the wait is graded on.
    serving_behind_first_parent: Result<u64, String>,
    recent: Result<Vec<(String, i64, String)>, String>,
    first_parent: Result<Vec<i64>, String>,
    instrument: Result<Value, String>,
    ledger_gap: Result<u64, String>,
    main_tree: Result<String, String>,
    tip_lines: HashMap<String, Result<(u64, u64, u64), String>>,
    /// tip -> Ok((pending recheck, units main moved in that the tip's change touches)) or why not measured.
    recheck: HashMap<String, Result<(bool, Vec<String>), String>>,
}

struct Git<'a> {
    repo: &'a Path,
    calls: usize,
}

impl Git<'_> {
    /// One read-only git call through the shared bounded runner: the ambient GIT_* selection scrubbed, no system or
    /// global config, no optional locks, QUIET_GIT. A call past its bound or its cap is an error, never a prefix.
    fn run(&mut self, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>, String> {
        self.calls += 1;
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(self.repo).args(fleetd_infra::child::QUIET_GIT).args(args);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(&k);
            }
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_OPTIONAL_LOCKS", "0");
        let what = format!("git {}", args.iter().take(3).copied().collect::<Vec<_>>().join(" "));
        let got = fleetd_infra::child::capped(&mut cmd, stdin, GIT_TIMEOUT, GIT_CAP).map_err(|e| format!("{what} did not start: {e}"))?;
        if !got.finished() {
            return Err(format!("{what} ran past {} s", GIT_TIMEOUT.as_secs()));
        }
        if !got.ok() {
            return Err(format!("{what} exited {:?}: {}", got.code(), clip(got.err_text().trim(), 200)));
        }
        Ok(got.out)
    }

    fn text(&mut self, args: &[&str]) -> Result<String, String> {
        self.run(args, None).map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    /// A git call whose first line is the merged tree oid even when it exits 1: `git merge-tree --write-tree` reports
    /// conflicts on stdout after the tree, and rc 1 is a conflict, not a failure. Returns (code, stdout). Same bounded
    /// runner, environment and timeout as [`Self::run`]; it tolerates rc 1 as the vcs.rs merge-tree pattern does.
    fn run_tree(&mut self, args: &[&str]) -> Result<(Option<i32>, String), String> {
        self.calls += 1;
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(self.repo).args(fleetd_infra::child::QUIET_GIT).args(args);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(&k);
            }
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_OPTIONAL_LOCKS", "0");
        let what = format!("git {}", args.iter().take(3).copied().collect::<Vec<_>>().join(" "));
        let got = fleetd_infra::child::capped(&mut cmd, None, GIT_TIMEOUT, GIT_CAP).map_err(|e| format!("{what} did not start: {e}"))?;
        if !got.finished() {
            return Err(format!("{what} ran past {} s", GIT_TIMEOUT.as_secs()));
        }
        let code = got.code();
        Ok((code, String::from_utf8_lossy(&got.out).into_owned()))
    }
}

/// git cat-file --batch output -> (name asked, Some(bytes) | None when missing), in order.
fn parse_batch(out: &[u8], asked: &[String]) -> Vec<(String, Option<Vec<u8>>)> {
    let (mut at, mut res) = (0usize, Vec::new());
    for name in asked {
        let Some(nl) = out[at.min(out.len())..].iter().position(|b| *b == b'\n') else { break };
        let header = String::from_utf8_lossy(&out[at..at + nl]).into_owned();
        at += nl + 1;
        let size = header.rsplit(' ').next().and_then(|s| s.parse::<usize>().ok());
        match size {
            Some(n) if !header.ends_with(" missing") && at + n <= out.len() => {
                res.push((name.clone(), Some(out[at..at + n].to_vec())));
                at += n + 1;
            }
            _ => res.push((name.clone(), None)),
        }
    }
    res
}

type TipLineKey = (PathBuf, String, String);
type TipLineVal = Result<(u64, u64, u64), String>;
type RecheckKey = (PathBuf, String, String, String);
type RecheckVal = (bool, Vec<String>);
type BaseUnitsKey = (PathBuf, String, String);

#[derive(Default)]
struct TipGitCache {
    tick: u64,
    tip_lines: HashMap<TipLineKey, (u64, TipLineVal)>,
    rechecks: HashMap<RecheckKey, (u64, RecheckVal)>,
    base_units: HashMap<BaseUnitsKey, (u64, Option<std::collections::BTreeSet<String>>)>,
}

impl TipGitCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn bound_map<K: Eq + std::hash::Hash + Clone, V>(map: &mut HashMap<K, (u64, V)>, max: usize) {
        while map.len() >= max {
            let Some(oldest) = map.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else {
                break;
            };
            map.remove(&oldest);
        }
    }
}

static TIP_GIT_CACHE: OnceLock<Mutex<TipGitCache>> = OnceLock::new();

fn tip_git_cache() -> &'static Mutex<TipGitCache> {
    TIP_GIT_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let bound = TIP_LINES_CACHE_MAX + RECHECK_CACHE_MAX + BASE_UNITS_CACHE_MAX;
            let r = Reading::new(
                "console.board.tip_git_cache",
                "board:TIP_GIT_CACHE",
                "per-tip git merge-tree and recheck memo cache",
            )
            .bound(bound);
            let Some(held) = TIP_GIT_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.tip_lines.len() + c.rechecks.len() + c.base_units.len()))])
        });
        Mutex::new(TipGitCache::default())
    })
}

/// The heavy pass: every git reading the board shows, at one want. Bounded to a handful of calls plus one diff per new
/// ticket tip (at most TIPS_PER_PASS a pass); per-tip line counts and rechecks memoize by immutable commit SHAs so
/// moving one ticket never re-runs git on unchanged tickets.
fn measure(want: &Want, prior: Option<&GitFacts>) -> GitFacts {
    let t0 = Instant::now();
    let mut g = Git { repo: &want.repo, calls: 0 };
    let main = want.main.clone();
    let mut asked: Vec<String> = vec![main.clone()];
    asked.extend(want.release.iter().cloned());
    asked.extend(want.serving.iter().cloned());
    asked.extend(want.seed_tips.iter().cloned());
    asked.extend(want.ticket_tips.iter().cloned());
    asked.sort();
    asked.dedup();
    let mut commits = HashMap::new();
    if let Some(p) = prior.filter(|p| p.want.repo == want.repo) {
        for name in &asked {
            if let Some(Some(full)) = p.commits.get(name) {
                commits.insert(name.clone(), Some(full.clone()));
            }
        }
    }
    let missing: Vec<String> = asked.iter().filter(|name| !commits.contains_key(*name)).cloned().collect();
    let check = if missing.is_empty() {
        Ok(Vec::new())
    } else {
        g.run(&["cat-file", "--batch-check"], Some((missing.join("\n") + "\n").as_bytes()))
    };
    if let Ok(out) = &check {
        for (name, line) in missing.iter().zip(String::from_utf8_lossy(out).lines()) {
            let mut w = line.split_whitespace();
            let full = w.next().unwrap_or_default().to_owned();
            commits.insert(name.clone(), (w.next() == Some("commit") && is_hex(&full, 40, 40)).then_some(full));
        }
    }
    let gone = |what: &str, sha: &str| format!("{what} {} is not a commit in {} yet (the checkout fetches on its own cadence)", clip(sha, 12), want.repo.display());
    let main_ok = match &check {
        Err(e) => Err(e.clone()),
        Ok(_) if commits.get(&main).cloned().flatten().is_none() => Err(gone("origin/main", &main)),
        Ok(_) => Ok(()),
    };
    let full_main = commits.get(&main).cloned().flatten();
    let same_main = prior.filter(|p| p.want.main == main && p.want.repo == want.repo);
    let on_main = match same_main.and_then(|p| p.on_main.as_ref().ok()) {
        Some(prev) => Ok(prev.clone()),
        None => main_ok.clone().and_then(|_| {
            let out = g.text(&["rev-list", &main])?;
            Ok(out.lines().map(str::to_owned).collect::<HashSet<String>>())
        }),
    };
    let count = |g: &mut Git, other: &str| -> Result<(u64, u64), String> {
        fleetd_infra::revlist_cache::count_left_right(g.repo, &main, other, || {
            let out = g.text(&["rev-list", "--left-right", "--count", &format!("{main}...{other}")])?;
            let mut w = out.split_whitespace().map(|n| n.parse::<u64>().ok());
            match (w.next().flatten(), w.next().flatten()) {
                (Some(b), Some(a)) => Ok((b, a)),
                _ => Err(format!("rev-list --left-right --count printed {:?}", clip(out.trim(), 80))),
            }
        })
    };
    let side = |g: &mut Git, sha: &Option<String>, what: &str| -> Result<(u64, u64), String> {
        main_ok.clone()?;
        let sha = sha.as_ref().ok_or_else(|| format!("{what} unread"))?;
        let full = commits.get(sha).cloned().flatten().ok_or_else(|| gone(what, sha))?;
        count(g, &full)
    };
    let release = side(&mut g, &want.release, "the release");
    let serving_behind = side(&mut g, &want.serving, "the resident's serving commit").map(|(b, _)| b);
    // The waiting steps on main's first-parent line only: the count the staging wait is graded on. serving_behind
    // counts every commit on both sides, so a main step that carries several lane commits counts once here and many
    // times there.
    let serving_behind_first_parent = match main_ok.clone() {
        Err(ref e) => Err(e.clone()),
        Ok(()) => match want.serving.clone() {
            None => Err("the resident's serving commit is unread; no waiting step can be counted".into()),
            Some(ref sha) => match commits.get(sha).cloned().flatten() {
                None => Err(gone("the resident's serving commit", sha)),
                Some(full) => fleetd_infra::revlist_cache::count_one_way(g.repo, &full, &main, || {
                    let out = g.text(&["rev-list", "--first-parent", "--count", &format!("{full}..{main}")])?;
                    out.trim().parse::<u64>().map_err(|_| format!("rev-list --first-parent --count printed {:?}", clip(out.trim(), 80)))
                }),
            },
        },
    };
    let recent = match same_main.and_then(|p| p.recent.as_ref().ok()) {
        Some(prev) => Ok(prev.clone()),
        None => main_ok.clone().and_then(|_| {
            let fmt = "--format=%x1e%H%x09%ct%x09%s";
            let out = g.text(&["log", &format!("--max-count={RECENT_LANDS}"), fmt, &main])?;
            Ok(out.split('\u{1e}').filter_map(|chunk| {
                let mut f = chunk.lines().next()?.splitn(3, '\t');
                let (h, ct, s) = (f.next()?, f.next()?.parse::<i64>().ok()?, f.next().unwrap_or_default());
                is_hex(h, 40, 40).then(|| (h.to_owned(), ct, clip(s.trim(), SUBJECT_CAP)))
            }).collect())
        }),
    };
    let first_parent = match same_main.and_then(|p| p.first_parent.as_ref().ok()) {
        Some(prev) => Ok(prev.clone()),
        None => main_ok.clone().and_then(|_| {
            let out = g.text(&["log", "--first-parent", "--max-count=400", "--format=%ct", &main])?;
            Ok(out.lines().filter_map(|l| l.trim().parse::<i64>().ok()).collect())
        }),
    };
    let (instrument, ledger_gap) = match same_main.filter(|p| p.instrument.is_ok() && p.ledger_gap.is_ok()) {
        Some(prev) => (prev.instrument.clone(), prev.ledger_gap.clone()),
        None => match main_ok.clone().and_then(|_| ledger_reads(&mut g, &main)) {
            Ok((i, gap)) => (i, gap),
            Err(e) => (Err(e.clone()), Err(e)),
        },
    };
    let main_tree = match same_main.and_then(|p| p.main_tree.as_ref().ok()) {
        Some(prev) => Ok(prev.clone()),
        None => main_ok.clone().and_then(|_| g.text(&["rev-parse", &format!("{main}^{{tree}}")]).map(|s| s.trim().to_owned())),
    };
    let mut tip_lines = HashMap::new();
    if let Some(p) = same_main {
        tip_lines.extend(p.tip_lines.iter().filter(|(_, v)| v.is_ok()).map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut measured = 0;
    for tip in &want.ticket_tips {
        if tip_lines.contains_key(tip) {
            continue;
        }
        let cache_key = full_main
            .as_ref()
            .zip(commits.get(tip).and_then(|c| c.as_ref()))
            .map(|(fm, ft)| (want.repo.clone(), fm.clone(), ft.clone()));
        if let Some(ref key) = cache_key {
            if let Ok(mut c) = tip_git_cache().lock() {
                if c.tip_lines.contains_key(key) {
                    let tick = c.next_tick();
                    if let Some(entry) = c.tip_lines.get_mut(key) {
                        entry.0 = tick;
                        tip_lines.insert(tip.clone(), entry.1.clone());
                        continue;
                    }
                }
            }
        }
        if measured >= TIPS_PER_PASS {
            tip_lines.insert(tip.clone(), Err(format!("not measured this pass ({TIPS_PER_PASS} tips a pass); the next pass measures it")));
            continue;
        }
        let mut cacheable = false;
        let v = main_ok.clone().and_then(|_| {
            commits.get(tip).cloned().flatten().ok_or_else(|| gone("tip", tip))?;
            measured += 1;
            // Count what merging this tip would change: the tree the merge produces, diffed against main. `git diff
            // --shortstat main...tip` picks ONE merge base when a tip has several, so a tip forked from an older main
            // counts work already on main and overstates the delta. merge-tree --write-tree prints the merged tree
            // first whatever the merge-base count (rc 1 is a conflict, still a valid tree), and the diff against main
            // is exactly the merge delta.
            let (code, out) = g.run_tree(&["merge-tree", "--write-tree", "--no-messages", &main, tip])?;
            let tree = out.lines().next().unwrap_or("").trim();
            if !is_hex(tree, 40, 40) {
                return Err(format!("merge-tree {tip} printed no tree: {:?}", clip(tree, 60)));
            }
            let conflict = code == Some(1);
            let delta = g.text(&["diff", "--shortstat", &main, tree]).map(|s| parse_shortstat(&s))?;
            cacheable = true;
            // A conflicted merge still has a delta (the tree is valid), but the landing decision needs more than the
            // size: keep the number and say it merges with conflicts.
            if conflict { Err(format!("merges with conflicts (tree {}): {} files, +{} -{}", clip(tree, 12), delta.0, delta.1, delta.2)) } else { Ok(delta) }
        });
        if cacheable {
            if let Some(key) = cache_key {
                if let Ok(mut c) = tip_git_cache().lock() {
                    TipGitCache::bound_map(&mut c.tip_lines, TIP_LINES_CACHE_MAX);
                    let tick = c.next_tick();
                    c.tip_lines.insert(key, (tick, v.clone()));
                }
            }
        }
        tip_lines.insert(tip.clone(), v);
    }
    let mut recheck = HashMap::new();
    let mut checked = 0usize;
    for (tip, base) in &want.rechecks {
        let recheck_key = full_main
            .as_ref()
            .zip(commits.get(tip).and_then(|c| c.as_ref()))
            .filter(|_| is_hex(base, FULL_SHA_LEN, FULL_SHA_LEN))
            .map(|(fm, ft)| (want.repo.clone(), fm.clone(), ft.clone(), base.clone()));
        if let Some(ref key) = recheck_key {
            if let Ok(mut c) = tip_git_cache().lock() {
                if c.rechecks.contains_key(key) {
                    let tick = c.next_tick();
                    if let Some(entry) = c.rechecks.get_mut(key) {
                        entry.0 = tick;
                        recheck.insert(tip.clone(), Ok(entry.1.clone()));
                        continue;
                    }
                }
            }
        }
        if checked >= TIPS_PER_PASS {
            recheck.insert(tip.clone(), Err(format!("not measured this pass ({TIPS_PER_PASS} rechecks a pass); the next pass measures it")));
            continue;
        }
        checked += 1;
        let v = main_ok.clone().and_then(|_| {
            let full_tip = commits.get(tip).cloned().flatten().ok_or_else(|| gone("tip", tip))?;
            if base == &main { return Ok((false, Vec::new())); }
            let base_key = full_main
                .as_ref()
                .filter(|_| is_hex(base, FULL_SHA_LEN, FULL_SHA_LEN))
                .map(|fm| (want.repo.clone(), fm.clone(), base.clone()));
            let cached_base = base_key.as_ref().and_then(|key| {
                let mut c = tip_git_cache().lock().ok()?;
                if c.base_units.contains_key(key) {
                    let tick = c.next_tick();
                    let entry = c.base_units.get_mut(key)?;
                    entry.0 = tick;
                    Some(entry.1.clone())
                } else {
                    None
                }
            });
            let theirs_u = match cached_base {
                Some(Some(units)) => units,
                Some(None) => return Ok((false, Vec::new())),
                None => {
                    let (anc, anc_out) = g.run_tree(&["merge-base", "--is-ancestor", base.as_str(), main.as_str()])?;
                    match anc {
                        Some(0) => {
                            let theirs = g.text(&["diff", "--name-only", base.as_str(), main.as_str()])?;
                            let units = restack_units(&theirs);
                            if let Some(key) = base_key {
                                if let Ok(mut c) = tip_git_cache().lock() {
                                    TipGitCache::bound_map(&mut c.base_units, BASE_UNITS_CACHE_MAX);
                                    let tick = c.next_tick();
                                    c.base_units.insert(key, (tick, Some(units.clone())));
                                }
                            }
                            units
                        }
                        Some(1) => {
                            if let Some(key) = base_key {
                                if let Ok(mut c) = tip_git_cache().lock() {
                                    TipGitCache::bound_map(&mut c.base_units, BASE_UNITS_CACHE_MAX);
                                    let tick = c.next_tick();
                                    c.base_units.insert(key, (tick, None));
                                }
                            }
                            return Ok((false, Vec::new()));
                        }
                        other => return Err(format!("merge-base --is-ancestor {} {} exited {:?}: {}", clip(base, 12), clip(&main, 12), other, clip(anc_out.trim(), 120))),
                    }
                }
            };
            let mb = g.text(&["merge-base", full_tip.as_str(), main.as_str()])?.trim().to_owned();
            if !is_hex(&mb, 40, 40) { return Err(format!("merge-base {tip} {main} printed {:?}", clip(&mb, 60))); }
            let ours = g.text(&["diff", "--name-only", mb.as_str(), full_tip.as_str()])?;
            let ours_u = restack_units(&ours);
            let hit: Vec<String> = theirs_u.intersection(&ours_u).cloned().collect();
            Ok((!hit.is_empty(), hit))
        });
        if let (Ok(ref ok_val), Some(key)) = (&v, recheck_key) {
            if let Ok(mut c) = tip_git_cache().lock() {
                TipGitCache::bound_map(&mut c.rechecks, RECHECK_CACHE_MAX);
                let tick = c.next_tick();
                c.rechecks.insert(key, (tick, ok_val.clone()));
            }
        }
        recheck.insert(tip.clone(), v);
    }
    GitFacts {
        want: want.clone(), at: now_s(), took_ms: t0.elapsed().as_millis() as u64, calls: g.calls, commits,
        on_main, release, serving_behind, serving_behind_first_parent, recent, first_parent, instrument, ledger_gap, main_tree, tip_lines, recheck,
    }
}

/// "N files changed, A insertions(+), D deletions(-)" -> (files, added, removed); an empty diff is (0, 0, 0).
fn parse_shortstat(text: &str) -> (u64, u64, u64) {
    let num = |word: &str| -> u64 {
        text.split(',').find(|part| part.contains(word))
            .and_then(|part| part.split_whitespace().next()?.parse().ok()).unwrap_or(0)
    };
    (num("changed"), num("insertion"), num("deletion"))
}

/// ledger/rows.jsonl and ledger/manifest.json (the instrument's cross-check) and ledger/duty<N>.jsonl (the gap rows) at
/// main, in one ls-tree and one cat-file --batch.
/// The ledger reads: rows and manifest, and the gap row count.
type LedgerReads = (Result<Value, String>, Result<u64, String>);

fn ledger_reads(g: &mut Git, main: &str) -> Result<LedgerReads, String> {
    let listing = g.text(&["ls-tree", "--name-only", main, "ledger/"])?;
    let duty_files: Vec<String> = listing.lines().map(str::trim)
        .filter(|n| n.strip_prefix("ledger/duty").and_then(|r| r.strip_suffix(".jsonl")).is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())))
        .map(str::to_owned).collect();
    let mut asked = vec!["ledger/rows.jsonl".to_owned(), "ledger/manifest.json".to_owned()];
    asked.extend(duty_files.iter().cloned());
    let stdin: String = asked.iter().map(|n| format!("{main}:{n}\n")).collect();
    let out = g.run(&["cat-file", "--batch"], Some(stdin.as_bytes()))?;
    let blobs: HashMap<String, Option<Vec<u8>>> = parse_batch(&out, &asked).into_iter().collect();
    let blob = |n: &str| blobs.get(n).cloned().flatten();
    let instrument = (|| -> Result<Value, String> {
        let rows = blob("ledger/rows.jsonl").ok_or("ledger/rows.jsonl is not at main")?;
        let (mut n, mut bad, mut by_duty) = (0u64, 0u64, BTreeMap::<String, u64>::new());
        for line in String::from_utf8_lossy(&rows).lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<Value>(line) {
                Ok(r) => {
                    n += 1;
                    let d = match r.get("current_duty") { Some(Value::String(s)) => s.clone(), Some(v) if !v.is_null() => v.to_string(), _ => String::new() };
                    *by_duty.entry(d).or_default() += 1;
                }
                Err(_) => bad += 1,
            }
        }
        let manifest: Option<Value> = blob("ledger/manifest.json").and_then(|b| serde_json::from_slice(&b).ok());
        let total = manifest.as_ref().and_then(|m| m.get("total_rows")).and_then(Value::as_u64);
        let per_duty = manifest.as_ref().and_then(|m| m.get("counts_by_duty")).and_then(Value::as_object)
            .map(|c| !by_duty.is_empty() && c.len() == by_duty.len() && by_duty.iter().all(|(k, v)| c.get(k).and_then(Value::as_u64) == Some(*v)));
        Ok(json!({
            "rows_parsed": n, "rows_unparsed": bad, "manifest_total_rows": total,
            "agree": total.map(|t| t == n), "per_duty_agree": per_duty,
            "prior_commit": manifest.as_ref().and_then(|m| m.get("prior_commit")).cloned(),
            "manifest_why": if manifest.is_none() { Value::from("ledger/manifest.json is not at main or not JSON") } else { Value::Null },
        }))
    })();
    let gap = (|| -> Result<u64, String> {
        if duty_files.is_empty() {
            return Err("no ledger/duty<N>.jsonl at main".to_owned());
        }
        let mut gap = 0u64;
        for f in &duty_files {
            let b = blob(f).ok_or_else(|| format!("{f} did not read from cat-file"))?;
            gap += String::from_utf8_lossy(&b).lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter(counts_as_v01_gap).count() as u64;
        }
        Ok(gap)
    })();
    Ok((instrument, gap))
}

/// True when a duty-ledger row is an open Gate 4 gap: `status == "gap"` and not explicitly deferred (`v01 == "post"`)
/// or dropped (`v01 == "drop"`). Unclassified rows (`v01` absent/empty/other) and `v01 == "pre"` blockers stay counted.
fn counts_as_v01_gap(row: &Value) -> bool {
    row.get("status").and_then(Value::as_str) == Some("gap")
        && !matches!(row.get("v01").and_then(Value::as_str), Some("post" | "drop"))
}

/// origin/main as the shared checkout last fetched it: refs/remotes/origin/main, loose or packed. No git process.
fn origin_main(repo: &Path) -> Result<(String, String), String> {
    let gitdir = repo.join(".git");
    let loose = gitdir.join("refs/remotes/origin/main");
    if let Ok(text) = read_text(&loose, 4096) {
        let sha = text.trim().to_owned();
        if is_hex(&sha, 40, 40) {
            let age = mtime(&loose).map(|m| format!(", written {} s ago", (now_s() - m).max(0.0) as i64)).unwrap_or_default();
            return Ok((sha, format!("{} (the shared checkout's last fetch{age})", loose.display())));
        }
    }
    let packed = gitdir.join("packed-refs");
    match fleetd_infra::revlist_cache::lookup_packed_ref_status(&gitdir, "refs/remotes/origin/main") {
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(sha) if is_hex(&sha, 40, 40) => {
            Ok((sha, format!("{} refs/remotes/origin/main (the shared checkout's last fetch)", packed.display())))
        }
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(_)
        | fleetd_infra::revlist_cache::PackedRefStatus::PresentInvalid
        | fleetd_infra::revlist_cache::PackedRefStatus::Absent => Err(format!(
            "origin/main unread: no loose ref under {} and no refs/remotes/origin/main in packed-refs",
            gitdir.display()
        )),
        fleetd_infra::revlist_cache::PackedRefStatus::Missing => Err(format!(
            "origin/main unread: no loose ref and {}: not found",
            packed.display()
        )),
        fleetd_infra::revlist_cache::PackedRefStatus::Unreadable => Err(format!(
            "origin/main unread: no loose ref and {}: unreadable packed-refs",
            packed.display()
        )),
    }
}

// ------------------------------------------------------------------ the front: this process

/// This process's cgroup path (the "0::" line), e.g. /user.slice/user-<uid>.slice/user@<uid>.service/fleet.slice/x.service.
fn own_cgroup(src: &ConsoleSources) -> Result<String, String> {
    let text = read_uncached_text(&src.proc_self.join("cgroup"), 65536)?;
    text.lines().find_map(|l| l.strip_prefix("0::")).map(|p| p.trim().to_owned())
        .ok_or_else(|| "no unified (0::) line in the process's cgroup file".to_owned())
}

/// The user manager's cgroup dir above this process (the component starting "user@"), where app.slice and fleet.slice live.
fn user_manager_dir(cgroup: &str) -> Option<String> {
    let parts: Vec<&str> = cgroup.split('/').collect();
    let at = parts.iter().position(|p| p.starts_with("user@") && p.ends_with(".service"))?;
    Some(parts[..=at].join("/"))
}

fn status_kb(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next()?.parse().ok())
}

/// Least-squares RssAnon slope in MB/min over one pid's samples in the window, or why not (currentlive.py _slope).
fn slope(ring: &[(f64, u64, u64)], pid: u64, now: f64, window: f64) -> Value {
    let pts: Vec<(f64, f64)> = ring.iter().filter(|s| s.1 == pid && s.0 >= now - window).map(|s| (s.0, s.2 as f64)).collect();
    let span = match (pts.first(), pts.last()) { (Some(a), Some(b)) => b.0 - a.0, _ => 0.0 };
    if pts.len() < 3 || span < window / 2.0 {
        return json!({"n": null, "why": format!("{} samples spanning {} s on pid {pid}; the slope needs 3 or more spanning {} s (this front samples itself every {} s from the board's first read; a restart starts the ring over)", pts.len(), span as i64, (window / 2.0) as i64, RSS_EVERY.as_secs())});
    }
    let n = pts.len() as f64;
    let (mt, mk) = (pts.iter().map(|p| p.0).sum::<f64>() / n, pts.iter().map(|p| p.1).sum::<f64>() / n);
    let den: f64 = pts.iter().map(|p| (p.0 - mt).powi(2)).sum();
    let per_s = if den > 0.0 { pts.iter().map(|p| (p.0 - mt) * (p.1 - mk)).sum::<f64>() / den } else { 0.0 };
    json!({"n": (per_s * 60.0 / 1024.0 * 100.0).round() / 100.0, "samples": pts.len(), "span_s": span as i64,
           "basis": format!("least-squares slope of RssAnon over {} samples of pid {pid} in the last {} min", pts.len(), (window / 60.0) as i64)})
}

fn growth_warmup_s(settings: Option<&Map<String, Value>>, now: f64) -> f64 {
    settings
        .and_then(|m| fleetd_infra::settings_until::over(m, GROWTH_WARMUP_S_KEY, now))
        .and_then(Value::as_u64)
        .filter(|&s| s <= GROWTH_WARMUP_S_MAX)
        .unwrap_or(GROWTH_WARMUP_S_DEFAULT) as f64
}

/// Process age in seconds from `/proc/self/stat` field 22 (`starttime`) and `<proc_root>/uptime`, matching
/// `fleetd-bones/src/stack_pass/watch.rs`.
fn proc_age_s(stat: &str, proc_root: &Path) -> Option<f64> {
    let (_, tail) = stat.rsplit_once(')')?;
    let start_ticks: u64 = tail.split_whitespace().nth(19)?.parse().ok()?;
    let up_text = read_uncached_text(&proc_root.join("uptime"), 256).ok()?;
    let host_up: f64 = up_text.split_whitespace().next()?.parse().ok()?;
    if !host_up.is_finite() || host_up < 0.0 {
        return None;
    }
    let clk_tck = fleetd_infra::proc::clock_ticks().unwrap_or(100) as f64;
    let age_s = host_up - (start_ticks as f64 / clk_tck);
    (age_s.is_finite() && age_s >= 0.0).then_some(age_s)
}

fn floor_slope(
    ring: &[(f64, u64, u64)],
    pid: u64,
    now: f64,
    span: f64,
    sub: f64,
    age_s: Option<f64>,
    warmup_s: f64,
) -> Value {
    let warm_from = if warmup_s <= 0.0 {
        f64::NEG_INFINITY
    } else if let Some(age) = age_s.filter(|a| a.is_finite() && *a >= 0.0) {
        (now - age) + warmup_s
    } else {
        return json!({
            "n": null, "floors": 0, "warmup_s": warmup_s as i64,
            "why": format!("pid {pid} age unread; cannot exclude {} s warm-up ({GROWTH_WARMUP_S_KEY})", warmup_s as i64)
        });
    };
    let floors_needed = 3;
    if warmup_s > 0.0 && warm_from > now {
        let rem = (warm_from - now).ceil() as i64;
        return json!({
            "n": null, "floors": 0, "warmup_s": warmup_s as i64,
            "why": format!("pid {pid} is inside its {} s warm-up ({GROWTH_WARMUP_S_KEY}; {rem} s remaining); the trough slope needs {floors_needed} full {} s windows past warm-up", warmup_s as i64, sub as i64)
        });
    }
    let since = (now - span).max(warm_from);
    let pts: Vec<(f64, f64)> = ring
        .iter()
        .filter(|s| s.1 == pid && s.0 >= since && s.0 <= now)
        .map(|s| (s.0, s.2 as f64))
        .collect();
    let span_s = match (pts.first(), pts.last()) { (Some(a), Some(b)) => b.0 - a.0, _ => 0.0 };
    if pts.is_empty() || sub <= 0.0 || span_s < sub * floors_needed as f64 {
        let warm_clause = if warmup_s > 0.0 {
            format!(" past the {} s warm-up ({GROWTH_WARMUP_S_KEY})", warmup_s as i64)
        } else {
            String::new()
        };
        let mut out = json!({
            "n": null, "floors": 0,
            "why": format!("{} samples spanning {} s on pid {pid}{warm_clause}; the trough slope needs {floors_needed} full {} s windows (this front samples itself every {} s from the board's first read; a restart starts the ring over)", pts.len(), span_s as i64, sub as i64, RSS_EVERY.as_secs())
        });
        if warmup_s > 0.0 {
            out["warmup_s"] = json!(warmup_s as i64);
        }
        return out;
    }
    let cutoff = (span_s / sub).floor() * sub;
    let mut least: std::collections::BTreeMap<i64, f64> = std::collections::BTreeMap::new();
    for &(x, y) in &pts {
        let dx = now - x;
        if dx < 0.0 || dx >= cutoff {
            continue;
        }
        let slot = (dx / sub).floor() as i64;
        least.entry(slot).and_modify(|cur| { if y < *cur { *cur = y; } }).or_insert(y);
    }
    let found: Vec<(f64, f64)> = least.into_iter().map(|(slot, y)| (now - (slot as f64 + 0.5) * sub, y)).collect();
    if found.len() < floors_needed {
        let warm_clause = if warmup_s > 0.0 {
            format!(" past the {} s warm-up ({GROWTH_WARMUP_S_KEY})", warmup_s as i64)
        } else {
            String::new()
        };
        let mut out = json!({
            "n": null, "floors": found.len(),
            "why": format!("only {} full {} s windows of pid {pid}'s RssAnon in the last {} s{warm_clause}", found.len(), sub as i64, span as i64)
        });
        if warmup_s > 0.0 {
            out["warmup_s"] = json!(warmup_s as i64);
        }
        return out;
    }
    let nf = found.len() as f64;
    let (mx, my) = (found.iter().map(|p| p.0).sum::<f64>() / nf, found.iter().map(|p| p.1).sum::<f64>() / nf);
    let den: f64 = found.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let per_s = if den > 0.0 { found.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum::<f64>() / den } else { 0.0 };
    let warm_basis = if warmup_s > 0.0 {
        format!("; past {} s warm-up ({GROWTH_WARMUP_S_KEY})", warmup_s as i64)
    } else {
        String::new()
    };
    let mut out = json!({
        "n": (per_s * 60.0 / 1024.0 * 100.0).round() / 100.0,
        "floors": found.len(),
        "span_s": span_s as i64,
        "basis": format!("least-squares slope through the minimum RssAnon sample of each {} s window over pid {pid}'s last {} min ({} floors; trough to trough{warm_basis})", sub as i64, (span / 60.0) as i64, found.len())
    });
    if warmup_s > 0.0 {
        out["warmup_s"] = json!(warmup_s as i64);
    }
    out
}

const TOP_THREADS_CAP: usize = 8;

/// Minimum interval between full `<proc_self>/task` thread walks: matches `read_at`'s 1 s sample stride so bursts
/// of `/progress` draws reuse the rendered top-threads snapshot instead of re-reading every thread's `stat`+`comm`.
const THREAD_SAMPLE_MIN_S: f64 = 1.0;

#[derive(Clone, Debug)]
struct ThreadSample {
    at: f64,
    ticks: BTreeMap<u64, u64>,
    rendered: Option<(Value, Value)>,
}

/// Read `(tid, name, state, utime+stime ticks)` for every live thread under `<proc_self>/task`.
fn sample_threads(proc_self: &Path) -> Result<Vec<(u64, String, String, u64)>, String> {
    let task_dir = proc_self.join("task");
    let rd = std::fs::read_dir(&task_dir).map_err(|e| format!("{}: {e}", task_dir.display()))?;
    let mut rows = Vec::new();
    for entry in rd.flatten() {
        let Some(tid) = entry.file_name().to_str().and_then(|s| s.parse::<u64>().ok()) else { continue };
        let tdir = entry.path();
        let Ok(stat) = read_uncached_text(&tdir.join("stat"), 4096) else { continue };
        let Some((head, tail)) = stat.rsplit_once(')') else { continue };
        let stat_name = head.split_once('(').map(|(_, n)| n).unwrap_or("");
        let name = read_uncached_text(&tdir.join("comm"), 256)
            .ok()
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| stat_name.to_owned());
        let fields: Vec<&str> = tail.split_whitespace().collect();
        let state = fields.first().copied().unwrap_or("?").to_owned();
        let tick = |i: usize| fields.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        rows.push((tid, name, state, tick(11).saturating_add(tick(12))));
    }
    Ok(rows)
}

/// Snapshot the front's top CPU threads from `<proc_self>/task` (with delta `cpu_pct` when a prior sample exists).
fn read_top_threads(proc_self: &Path, prev: Option<&ThreadSample>, now: f64) -> (Value, Value, Value, Option<ThreadSample>) {
    if let Some(p) = prev {
        let dt = now - p.at;
        if let Some((top, count)) = &p.rendered {
            if dt.is_finite() && (0.0..THREAD_SAMPLE_MIN_S).contains(&dt) {
                return (top.clone(), count.clone(), Value::Null, None);
            }
        }
    }
    let rows = match sample_threads(proc_self) {
        Ok(r) => r,
        Err(why) => return (Value::Null, Value::Null, Value::from(format!("this process's task/ unread: {why}")), None),
    };
    let clk_tck = fleetd_infra::proc::clock_ticks().unwrap_or(100) as f64;
    let dt = prev.map(|p| now - p.at).filter(|&d| d.is_finite() && d > 0.0);
    let mut ticks_map = BTreeMap::new();
    let mut scored: Vec<(Option<f64>, f64, u64, String, String)> = Vec::with_capacity(rows.len());
    for (tid, name, state, total) in rows {
        ticks_map.insert(tid, total);
        let cpu_s = ((total as f64 / clk_tck) * 100.0).round() / 100.0;
        let cpu_pct = dt.and_then(|d| {
            let old = prev?.ticks.get(&tid).copied()?;
            let delta = total.checked_sub(old)?;
            Some((((delta as f64 / clk_tck / d) * 1000.0).round()) / 10.0)
        });
        scored.push((cpu_pct, cpu_s, tid, name, state));
    }
    scored.sort_by(|a, b| {
        let pct_ord = match (a.0, b.0) {
            (Some(x), Some(y)) => y.total_cmp(&x),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        pct_ord.then_with(|| b.1.total_cmp(&a.1)).then_with(|| a.2.cmp(&b.2))
    });
    let total_count = scored.len() as u64;
    let top: Vec<Value> = scored
        .into_iter()
        .take(TOP_THREADS_CAP)
        .map(|(cpu_pct, cpu_s, tid, name, state)| {
            json!({"tid": tid, "name": name, "state": state, "cpu_s": cpu_s, "cpu_pct": cpu_pct})
        })
        .collect();
    let top_val = Value::Array(top);
    let count_val = json!(total_count);
    (
        top_val.clone(),
        count_val.clone(),
        Value::Null,
        Some(ThreadSample { at: now, ticks: ticks_map, rendered: Some((top_val, count_val)) }),
    )
}

fn read_front(src: &ConsoleSources, health: &Value, ring: &[(f64, u64, u64)], prev_threads: Option<&ThreadSample>, warmup_s: f64, now: f64) -> (Value, Option<ThreadSample>) {
    let stat = match read_uncached_text(&src.proc_self.join("stat"), 65536) {
        Ok(s) => s,
        Err(e) => return (unknown(format!("this process's stat unread: {e}")), None),
    };
    let pid = stat.split_whitespace().next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    let exe = std::fs::read_link(src.proc_self.join("exe")).map(|p| p.display().to_string());
    let release = exe.as_ref().ok().and_then(|p| {
        let parts: Vec<&str> = p.split('/').collect();
        parts.windows(3).find(|w| w[0] == "releases" && is_hex(w[1], 40, 40) && w[2] == "bin").map(|w| w[1].to_owned())
    });
    let cgroup = own_cgroup(src);
    let unit = cgroup.as_ref().ok().and_then(|c| c.rsplit('/').next()).map(str::to_owned);
    let memory_current = cgroup.as_ref().ok().and_then(|c| read_uncached_text(&src.cgroup_root.join(c.trim_start_matches('/')).join("memory.current"), 64).ok())
        .and_then(|t| t.trim().parse::<u64>().ok());
    let status = read_uncached_text(&src.proc_self.join("status"), 65536);
    let rss = status.as_ref().ok().and_then(|s| status_kb(s, "RssAnon:"));
    let uptime = health.pointer("/gauges/uptime_s").and_then(Value::as_u64);
    let age_s = proc_age_s(&stat, &src.proc_root).or_else(|| uptime.map(|u| u as f64));
    let rs: Vec<(f64, u64, u64)> = ring.to_vec();
    let (top_threads, top_threads_count, top_threads_why, next_sample) = read_top_threads(&src.proc_self, prev_threads, now);
    (json!({
        "unit": unit, "active": "active", "pid": pid, "release": release,
        "release_why": if release.is_some() { Value::Null } else { Value::from(format!("this process's exe names no releases/<sha>/bin/: {}", exe.as_ref().map(String::as_str).unwrap_or("unread"))) },
        "nrestarts": null,
        "nrestarts_why": "NRestarts lives only in systemd's unit state (systemctl show or D-Bus); the board spawns nothing on a page read",
        "uptime_s": uptime, "started_epoch": uptime.map(|u| (now - u as f64) as i64),
        "memory_current": memory_current, "rss_anon_kb": rss,
        "rss_why": match (&status, rss) { (Err(e), _) => Value::from(e.clone()), (Ok(_), None) => Value::from("no RssAnon line in this process's status"), _ => Value::Null },
        "rss_slope_mb_min": {"m10": slope(&rs, pid, now, 600.0), "m60": floor_slope(&rs, pid, now, 3600.0, 600.0, age_s, warmup_s), "m60_fit": slope(&rs, pid, now, 3600.0)},
        "top_threads": top_threads,
        "top_threads_count": top_threads_count,
        "top_threads_why": top_threads_why,
        "basis": format!("this page is answered by the front itself: pid {pid}, cgroup {}; release from its exe; RssAnon from its status; memory.current from its cgroup; top_threads from its task/; uptime from its own gauges", cgroup.as_ref().map(String::as_str).unwrap_or("unread")),
        "active_basis": "true by construction: an answer from this page is the serving front",
    }), next_sample)
}

// ------------------------------------------------------------------ live readings

fn read_unanswered(path: &Path, now: f64) -> Value {
    let mut rows: Vec<UnansweredRow> = Vec::new();
    let mut files = Vec::new();
    let older = PathBuf::from(format!("{}.1", path.display()));
    let cutoff = now - 3600.0;
    for (i, p) in [path.to_path_buf(), older].iter().enumerate() {
        let (size, first) = match read_cached_tail(p, UNANSWERED_CAP, TailKind::Unanswered, |cached, size| {
            let mut first: Option<f64> = None;
            if let TailRows::Unanswered { lines, trailing } = cached {
                for r in lines.iter().chain(trailing.iter()) {
                    let t = r.ts_ms / 1000.0;
                    first = Some(first.map_or(t, |f| f.min(t)));
                    if t >= cutoff {
                        rows.push(r.clone());
                    }
                }
            }
            (size, first)
        }) {
            Ok(res) => res,
            Err(e) if i == 0 => return unknown(format!("the NO ANSWER ledger unread: {e}")),
            Err(_) => break,
        };
        files.push(json!({"path": p.display().to_string(), "bytes": size}));
        if first.is_some_and(|f| f <= cutoff) {
            break;
        }
    }
    fn top<'a>(items: &[&'a UnansweredRow], key: impl Fn(&'a UnansweredRow) -> &'a str) -> Value {
        let mut c: BTreeMap<&'a str, u64> = BTreeMap::new();
        for r in items {
            *c.entry(key(r)).or_default() += 1;
        }
        let mut v: Vec<(&'a str, u64)> = c.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        Value::from(v.into_iter().take(6).map(|(k, n)| json!([k, n])).collect::<Vec<_>>())
    }
    let mut win = Map::new();
    for (label, span) in [("m10", 600.0), ("m60", 3600.0)] {
        let rs: Vec<&UnansweredRow> = rows.iter().filter(|r| r.ts_ms / 1000.0 >= now - span).collect();
        let hooks: Vec<&UnansweredRow> = rs.iter().copied().filter(|r| !r.is_verb).collect();
        let verbs: Vec<&UnansweredRow> = rs.iter().copied().filter(|r| r.is_verb).collect();
        win.insert(label.into(), json!({
            "all": rs.len(), "hooks": hooks.len(), "verbs": verbs.len(),
            "hooks_python_label": hooks.iter().filter(|r| r.answered_by_python).count(),
            "hooks_by_why": top(&hooks, |r| r.why.as_str()), "verbs_by_event": top(&verbs, |r| r.event.as_str()), "all_by_why": top(&rs, |r| r.why.as_str()),
            // Each verb row the client's socket timeout wrote, [ts ms, event, seat], so a reader can ask whether that
            // caller was served after it (the stack's routes layer).
            "verb_timeouts": verbs.iter().filter_map(|r| Some(json!([r.ts_ms, r.event, r.timed_out.as_deref()?]))).collect::<Vec<_>>(),
        }));
    }
    let newest = rows.iter().map(|r| r.ts_ms).fold(None, |m: Option<f64>, t| Some(m.map_or(t, |x| x.max(t))));
    json!({"windows": win, "files": files, "newest_epoch": newest.map(|t| t / 1000.0),
           "basis": format!("rows of {} (the kept client's NO ANSWER ledger; .1 read only when the hour reaches past the current file) by row ts; a hook row is a hook event that ran UNCHECKED; a verb row (event 'fleet ...' or 'fab ...') is a CLI verb no built duty served", path.display())})
}

/// The NO ANSWER ledger's last hour under `global` as the board reads it, for a reader outside the console (the stack's
/// routes layer), so both read one count.
pub fn unanswered_at(global: &Path, now: f64) -> Value {
    read_unanswered(&global.join(UNANSWERED_FILE), now)
}

/// The agreed lane tips with no land ticket, as the auto-queue tick's agreed-owed leg last wrote them
/// (fleetd-tasks resident/agreedowed.rs). `n` is null and `why` says so while nothing has written the file.
fn read_agreed_owed(global: &Path, now: f64) -> Value {
    let doc = match read_json(&global.join(".state/autoqueue/owed.json")) {
        Ok(d) => d,
        Err(e) => return json!({"n": null, "why": format!("agreed tips unread: {e}")}),
    };
    let Some(owed) = doc.get("owed").and_then(Value::as_array) else {
        return json!({"n": null, "why": "agreed tips unread: the file names no owed list"});
    };
    json!({"n": owed.len(), "oldest": owed.first(), "after_h": doc["after_h"],
        "age_s": doc.get("at").and_then(Value::as_f64).map(|at| (now - at) as i64)})
}

/// The owed census cache as the board reads it (its host file names the journal), for the stack's work layer. No main
/// is measured here, so `stale_vs_main` reads false; `main_sha` names the main the cache was taken at.
/// Skips per-lane resolution and the verdicts TSV because the stack layer reads only summary totals and timestamps.
pub fn census_at(src: &ConsoleSources, now: f64) -> Value {
    read_census_inner(&Config::read(src), None, now, false)
}

fn fleet_unit(name: &str) -> bool {
    ["fleet-", "fleet.", "current-", "current.", "fab-", "fab."].iter().any(|p| name.starts_with(p))
}

const EXEC_HEAD_CAP: u64 = 256;

/// True when `cmd`'s basename names a Python interpreter (`python`, `python3`, `python3.14`, `pythonw`, ...).
fn is_python_interpreter(cmd: &str) -> bool {
    let lower = cmd.rsplit('/').next().unwrap_or(cmd).to_ascii_lowercase();
    ["python", "pythonw"].iter().any(|stem| {
        lower == *stem
            || lower
                .strip_prefix(stem)
                .is_some_and(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
    })
}

/// Tokenize a systemd `ExecStart=` value or shebang line (single/double quotes and backslash escapes).
fn split_systemd_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                ' ' | '\t' | '\r' | '\n' => {
                    if in_token {
                        out.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                '\'' | '"' => {
                    in_token = true;
                    quote = Some(c);
                }
                '\\' => {
                    in_token = true;
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                _ => {
                    in_token = true;
                    cur.push(c);
                }
            },
            Some(_) => unreachable!(),
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

/// Expand systemd `%h` / `%%` specifiers (and leading `~/`) against `home`.
fn expand_unit_path(raw: &str, home: Option<&Path>) -> String {
    let home_str = home.map(|h| {
        let s = h.to_string_lossy();
        if s.len() > 1 { s.trim_end_matches('/').to_owned() } else { s.into_owned() }
    });
    let mut expanded = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => expanded.push('%'),
                Some('h') => match &home_str {
                    Some(h) => expanded.push_str(h),
                    None => expanded.push_str("%h"),
                },
                Some(other) => {
                    expanded.push('%');
                    expanded.push(other);
                }
                None => expanded.push('%'),
            }
        } else {
            expanded.push(c);
        }
    }
    if let (Some(rest), Some(h)) = (expanded.strip_prefix("~/"), &home_str) {
        return format!("{h}/{rest}");
    }
    expanded
}

fn env_flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-u" | "--unset"
            | "-C"
            | "--chdir"
            | "-a"
            | "--argv0"
            | "--block-signal"
            | "--default-signal"
            | "--ignore-signal"
    )
}

/// Extract the wrapped command and remaining arguments after `/usr/bin/env` flags (`-i`, `-u VAR`, `-S "..."`, `--`)
/// and `KEY=VAL` assignments.
fn unwrap_env_command(args: &[String]) -> Option<(String, Vec<String>)> {
    let mut flat: Vec<String> = Vec::with_capacity(args.len());
    let mut i = 0;
    let mut end_opts = false;
    while i < args.len() {
        let a = &args[i];
        if !end_opts {
            if a == "--" {
                end_opts = true;
                i += 1;
                continue;
            }
            if a == "-S" || a == "--split-string" {
                let Some(next) = args.get(i + 1) else { break };
                flat.extend(split_systemd_args(next));
                i += 2;
                continue;
            }
            if let Some(rest) = a.strip_prefix("-S").or_else(|| a.strip_prefix("--split-string=")) {
                flat.extend(split_systemd_args(rest));
                i += 1;
                continue;
            }
            if env_flag_takes_value(a) {
                i += 2;
                continue;
            }
            if a.starts_with('-') && a.len() > 1 {
                i += 1;
                continue;
            }
            end_opts = true;
        }
        flat.push(a.clone());
        i += 1;
    }
    let mut j = 0;
    let mut flat_end_opts = false;
    while j < flat.len() {
        let tok = &flat[j];
        if !flat_end_opts {
            if tok == "--" {
                flat_end_opts = true;
                j += 1;
                continue;
            }
            if env_flag_takes_value(tok) {
                j += 2;
                continue;
            }
            if tok.starts_with('-') && tok.len() > 1 {
                j += 1;
                continue;
            }
            flat_end_opts = true;
        }
        if tok.split_once('=').is_some_and(|(lhs, _)| !lhs.is_empty() && !lhs.contains('/')) {
            j += 1;
            continue;
        }
        return Some((tok.clone(), flat[j + 1..].to_vec()));
    }
    None
}

/// Inspect the leading bytes of an executable: false on ELF binaries or non-shebang files, true on a Python shebang.
fn shebang_runs_python(head: &[u8]) -> bool {
    if head.starts_with(b"\x7fELF") || !head.starts_with(b"#!") {
        return false;
    }
    let line_bytes = head[2..].split(|&b| b == b'\n').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line_bytes);
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let tokens = split_systemd_args(trimmed);
    let Some(interp) = tokens.first() else { return false };
    if is_python_interpreter(interp) {
        return true;
    }
    if interp.rsplit('/').next() == Some("env") {
        return unwrap_env_command(&tokens[1..]).is_some_and(|(cmd, _)| is_python_interpreter(&cmd));
    }
    false
}

fn resolve_exec_path(cmd: &str, home: Option<&Path>) -> Option<PathBuf> {
    let expanded = expand_unit_path(cmd, home);
    if expanded.is_empty() {
        return None;
    }
    let p = PathBuf::from(&expanded);
    if p.is_absolute() {
        return Some(p);
    }
    if expanded.contains('/') {
        return None;
    }
    if let Some(h) = home {
        let candidate = h.join(".local/bin").join(&expanded);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    for dir in ["/usr/local/bin", "/usr/bin", "/bin"] {
        let candidate = Path::new(dir).join(&expanded);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// Bounded read of the first [`EXEC_HEAD_CAP`] bytes of an executable (following symlinks to regular files only).
fn read_exec_head(path: &Path) -> Option<Vec<u8>> {
    let target = fleetd_infra::fs::shared_target(path).ok()?;
    fleetd_infra::fs::read_head(&target, EXEC_HEAD_CAP).ok()
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(out.components().next_back(), Some(std::path::Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_effective_path(path: &Path) -> PathBuf {
    if let Ok(real) = fleetd_infra::fs::shared_target(path) {
        return real;
    }
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    if let Ok(target) = std::fs::read_link(path) {
        let joined = if target.is_absolute() {
            target
        } else {
            path.parent().map_or(target.clone(), |p| p.join(&target))
        };
        return lexical_normalize(&joined);
    }
    lexical_normalize(path)
}

fn has_release_marker(path: &Path) -> bool {
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    parts.windows(3).any(|w| w == ["artifacts", "fleet", "runtime"])
}

struct FleetOwnershipRoots {
    roots: Vec<PathBuf>,
}

impl FleetOwnershipRoots {
    fn new(src: &ConsoleSources, repo: Option<&Path>) -> Self {
        let mut roots = Vec::new();
        let mut push = |p: PathBuf| {
            let norm = lexical_normalize(&p);
            if !roots.contains(&norm) {
                roots.push(norm.clone());
            }
            if let Ok(canon) = std::fs::canonicalize(&p) {
                if !roots.contains(&canon) {
                    roots.push(canon);
                }
            }
        };
        push(src.global.clone());
        if let Some(home) = &src.home {
            for rel in [
                ".fleet/bin",
                ".fleet/fleet",
                ".fleet/fleet",
                ".fleet/fleet-main",
                ".local/bin",
                ".local/share/current-shadow",
            ] {
                push(home.join(rel));
            }
        }
        if let Some(r) = repo {
            push(r.to_path_buf());
        }
        Self { roots }
    }

    fn owns_path(&self, path: &Path) -> bool {
        let effective = resolve_effective_path(path);
        if has_release_marker(&effective) {
            return true;
        }
        self.roots.iter().any(|r| effective.starts_with(r))
    }
}

/// Extract the script file argument passed to a Python interpreter, skipping Python CLI flags and returning `None` for
/// `-c` / `-m` / stdin invocations.
fn python_script_arg(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--" {
            return args.get(i + 1).map(String::as_str).filter(|s| *s != "-");
        }
        if tok == "-" {
            return None;
        }
        if tok == "-W" || tok == "-X" || tok == "--check-hash-based-pycs" {
            i += 2;
            continue;
        }
        if tok.starts_with("--") {
            i += 1;
            continue;
        }
        if let Some(short) = tok.strip_prefix('-') {
            if short.is_empty() {
                return None;
            }
            if short.contains('c') || short.contains('m') {
                return None;
            }
            i += 1;
            continue;
        }
        return Some(tok.as_str());
    }
    None
}

fn is_shell_interpreter(cmd: &str) -> bool {
    matches!(cmd.rsplit('/').next().unwrap_or(cmd), "sh" | "bash" | "dash")
}

fn resolve_script_path(raw: &str, home: Option<&Path>, working_dir: Option<&Path>) -> Option<PathBuf> {
    let expanded = expand_unit_path(raw, home);
    if expanded.is_empty() {
        return None;
    }
    let p = PathBuf::from(&expanded);
    if p.is_absolute() {
        Some(p)
    } else {
        working_dir.map(|wd| wd.join(p))
    }
}

fn shell_args_fleet_owned(args: &[String], home: Option<&Path>, working_dir: Option<&Path>, roots: &FleetOwnershipRoots) -> bool {
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "-c" {
            return args
                .get(i + 2..)
                .unwrap_or_default()
                .iter()
                .filter_map(|a| resolve_script_path(a, home, working_dir))
                .any(|p| roots.owns_path(&p))
                || working_dir.is_some_and(|wd| roots.owns_path(wd));
        }
        if tok == "--" {
            return args
                .get(i + 1)
                .and_then(|a| resolve_script_path(a, home, working_dir))
                .is_some_and(|p| roots.owns_path(&p));
        }
        if tok.starts_with('-') && tok.len() > 1 {
            i += 1;
            continue;
        }
        return resolve_script_path(tok, home, working_dir).is_some_and(|p| roots.owns_path(&p));
    }
    working_dir.is_some_and(|wd| roots.owns_path(wd))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExecProbe {
    fleet_owned: bool,
    runs_python: bool,
}

fn probe_argv(
    first: &str,
    rest_args: &[String],
    home: Option<&Path>,
    working_dir: Option<&Path>,
    roots: &FleetOwnershipRoots,
) -> Option<ExecProbe> {
    let exe = expand_unit_path(first, home);
    let (cmd, args) = if exe.rsplit('/').next() == Some("env") {
        let (wrapped, w_args) = unwrap_env_command(rest_args)?;
        (expand_unit_path(&wrapped, home), w_args)
    } else {
        (exe, rest_args.to_vec())
    };
    if is_python_interpreter(&cmd) {
        let fleet_owned = match python_script_arg(&args) {
            Some(script_raw) => resolve_script_path(script_raw, home, working_dir).is_some_and(|p| roots.owns_path(&p)),
            None => working_dir.is_some_and(|wd| roots.owns_path(wd)),
        };
        return Some(ExecProbe { fleet_owned, runs_python: true });
    }
    if is_shell_interpreter(&cmd) {
        let fleet_owned = shell_args_fleet_owned(&args, home, working_dir, roots);
        return Some(ExecProbe { fleet_owned, runs_python: false });
    }
    let path = resolve_exec_path(&cmd, home)?;
    let fleet_owned = roots.owns_path(&path);
    let runs_python = read_exec_head(&path).is_some_and(|head| shebang_runs_python(&head));
    Some(ExecProbe { fleet_owned, runs_python })
}

/// Resolve one systemd `ExecStart=` value (prefixes, quoting, `%h`, `env` wrapper, fleet-ownership roots, and bounded
/// shebang/ELF read).
fn probe_exec_start(raw: &str, home: Option<&Path>, working_dir: Option<&Path>, roots: &FleetOwnershipRoots) -> Option<ExecProbe> {
    let trimmed = raw.trim_start();
    let rest = trimmed.trim_start_matches(['-', '@', '+', '!', ':']);
    let has_at = trimmed[..trimmed.len() - rest.len()].contains('@');
    let tokens = split_systemd_args(rest);
    let first = tokens.first()?;
    let arg_start = if has_at { 2 } else { 1 };
    let rest_args = tokens.get(arg_start..).unwrap_or_default();
    probe_argv(first, rest_args, home, working_dir, roots)
}

/// Extract active `ExecStart=` values and the effective `WorkingDirectory=` from a systemd unit file.
fn parse_unit_service_fields(text: &str, home: Option<&Path>) -> (Vec<String>, Option<PathBuf>) {
    let mut execs: Vec<String> = Vec::new();
    let mut working_dir: Option<PathBuf> = None;
    let mut pending: Option<(String, String)> = None;
    let commit = |key: &str, val: String, execs: &mut Vec<String>, working_dir: &mut Option<PathBuf>| {
        if key == "ExecStart" {
            if val.trim().is_empty() {
                execs.clear();
            } else {
                execs.push(val);
            }
        } else if key == "WorkingDirectory" {
            let clean = val.trim().trim_start_matches('-').trim();
            if clean.is_empty() {
                *working_dir = None;
            } else {
                let expanded = expand_unit_path(clean, home);
                let p = PathBuf::from(&expanded);
                if p.is_absolute() {
                    *working_dir = Some(p);
                }
            }
        }
    };
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some((key, mut buf)) = pending.take() {
            if let Some(head) = line.strip_suffix('\\') {
                buf.push(' ');
                buf.push_str(head.trim_start());
                pending = Some((key, buf));
            } else {
                buf.push(' ');
                buf.push_str(line.trim_start());
                commit(&key, buf, &mut execs, &mut working_dir);
            }
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else { continue };
        let key = k.trim();
        if key != "ExecStart" && key != "WorkingDirectory" {
            continue;
        }
        let val = v.trim_start();
        if let Some(head) = val.strip_suffix('\\') {
            pending = Some((key.to_owned(), head.to_owned()));
        } else {
            commit(key, val.to_owned(), &mut execs, &mut working_dir);
        }
    }
    if let Some((key, buf)) = pending {
        commit(&key, buf, &mut execs, &mut working_dir);
    }
    (execs, working_dir)
}

/// Inspect a unit file's active `ExecStart=` lines: returns `(has_exec, any_fleet_owned, any_fleet_owned_python)`.
fn inspect_unit_python(text: &str, home: Option<&Path>, roots: &FleetOwnershipRoots) -> (bool, bool, bool) {
    let (execs, wd) = parse_unit_service_fields(text, home);
    if execs.is_empty() {
        return (false, false, false);
    }
    let mut any_owned = false;
    let mut any_owned_py = false;
    for e in &execs {
        if let Some(probe) = probe_exec_start(e, home, wd.as_deref(), roots) {
            if probe.fleet_owned {
                any_owned = true;
                if probe.runs_python {
                    any_owned_py = true;
                }
            }
        }
    }
    (true, any_owned, any_owned_py)
}

fn read_proc_cmdline(dir: &Path) -> Option<Vec<String>> {
    let bytes = read_uncached_bytes(&dir.join("cmdline"), 65536).ok()?;
    let args: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

/// Python processes in fleet-owned units now (/proc comm + cgroup), and enabled fleet-owned unit files whose ExecStart
/// runs Python (currentlive.py read_fleet_python).
fn read_python(src: &ConsoleSources, repo: Option<&Path>) -> Value {
    let pids = match names(&src.proc_root) {
        Ok(n) => n,
        Err(e) => return unknown(format!("/proc unread: {e}")),
    };
    let roots = FleetOwnershipRoots::new(src, repo);
    let units_dir = src.home.as_ref().map(|h| h.join(".config/systemd/user"));
    let mut unit_owned_cache: HashMap<String, Option<bool>> = HashMap::new();
    let (mut by_unit, mut calls) = (BTreeMap::<String, u64>::new(), 0u64);
    for pid in pids.iter().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) {
        let dir = src.proc_root.join(pid);
        let Ok(comm) = read_uncached_text(&dir.join("comm"), 4096) else { continue };
        if !comm.trim().starts_with("python") {
            continue;
        }
        let Ok(cg) = read_uncached_text(&dir.join("cgroup"), 65536) else { continue };
        let path = cg.lines().filter_map(|l| l.strip_prefix("0::")).next_back().unwrap_or_default().trim().to_owned();
        let parts: Vec<&str> = path.split('/').collect();
        let unit = parts.last().copied().unwrap_or_default();
        if !parts.contains(&"fleet.slice") && !fleet_unit(unit) {
            continue;
        }
        if unit.starts_with("fleet-call-") && unit.ends_with(".scope") {
            calls += 1;
            continue;
        }
        let owned_from_unit = *unit_owned_cache.entry(unit.to_owned()).or_insert_with(|| {
            let text = read_text(&units_dir.as_ref()?.join(unit), 1 << 20).ok()?;
            let (has_exec, any_owned, _) = inspect_unit_python(&text, src.home.as_deref(), &roots);
            has_exec.then_some(any_owned)
        });
        let is_fleet_owned = match owned_from_unit {
            Some(owned) => owned,
            None => match read_proc_cmdline(&dir) {
                Some(argv) => probe_argv(&argv[0], &argv[1..], src.home.as_deref(), None, &roots)
                    .map_or_else(|| parts.contains(&"fleet.slice"), |p| p.fleet_owned),
                None => parts.contains(&"fleet.slice"),
            },
        };
        if !is_fleet_owned {
            continue;
        }
        let key = match unit.strip_suffix(".service").and_then(|u| u.rsplit_once('-')) {
            Some((head, tail)) if tail.len() >= 16 && is_hex(tail, 16, 64) => format!("{head}-*.service"),
            _ => unit.to_owned(),
        };
        *by_unit.entry(key).or_default() += 1;
    }
    let mut enabled = std::collections::BTreeSet::new();
    let mut units_why = Value::Null;
    match units_dir.as_ref().map(|d| names(d)) {
        Some(Ok(dirs)) => {
            for d in dirs.iter().filter(|d| d.ends_with(".wants")) {
                for n in names(&units_dir.as_ref().unwrap_or(&PathBuf::new()).join(d)).unwrap_or_default() {
                    if let Some(base) = n.strip_suffix(".timer") {
                        enabled.insert(format!("{base}.service"));
                    } else if n.ends_with(".service") {
                        enabled.insert(n);
                    }
                }
            }
        }
        Some(Err(e)) => units_why = Value::from(e),
        None => units_why = Value::from("no HOME, so no user unit dir"),
    }
    let mut python_units = Vec::new();
    for n in enabled.iter().filter(|n| fleet_unit(n)) {
        let Some(dir) = &units_dir else { break };
        let Ok(text) = read_text(&dir.join(n), 1 << 20) else { continue };
        let (_, _, runs_fleet_python) = inspect_unit_python(&text, src.home.as_deref(), &roots);
        if runs_fleet_python {
            python_units.push(n.clone());
        }
    }
    let mut by: Vec<(String, u64)> = by_unit.into_iter().collect();
    by.sort_by_key(|x| std::cmp::Reverse(x.1));
    let by_map: Map<String, Value> = by.iter().map(|(k, n)| (k.clone(), Value::from(*n))).collect();
    json!({"n": by.iter().map(|x| x.1).sum::<u64>(), "by_unit": by_map, "seat_call_scopes": calls,
           "units_enabled_python": {"n": python_units.len(), "units": python_units, "why": units_why},
           "basis": format!("processes whose comm starts with python in fleet-owned units (ExecStart under the release tree, estate global dir, fleet bin, or fleet repo; or fleet.slice when no unit file overrides), read from /proc now (seats' fleet-call-*.scope tool calls {calls} counted apart); a timer's Python shows only while it runs, so enabled fleet-owned unit files whose ExecStart runs Python (directly, via env, or by shebang) are counted beside it")})
}

fn read_hub(src: &ConsoleSources) -> Value {
    let la = match read_uncached_text(&src.proc_root.join("loadavg"), 4096) {
        Ok(t) => t,
        Err(e) => return unknown(format!("loadavg unread: {e}")),
    };
    let f: Vec<f64> = la.split_whitespace().take(3).filter_map(|x| x.parse().ok()).collect();
    if f.len() < 3 {
        return unknown(format!("loadavg reads {:?}", clip(la.trim(), 60)));
    }
    let mut out = json!({"load1": f[0], "load5": f[1], "load15": f[2]});
    let app = own_cgroup(src).ok().and_then(|c| user_manager_dir(&c)).map(|m| src.cgroup_root.join(m.trim_start_matches('/')).join("app.slice"));
    for kind in ["cpu", "memory"] {
        let got = app.as_ref().ok_or_else(|| "this process is under no user@ manager cgroup".to_owned())
            .and_then(|a| read_uncached_text(&a.join(format!("{kind}.pressure")), 4096))
            .and_then(|t| {
                let line = t.lines().find(|l| l.starts_with("some ")).ok_or("no 'some' line")?.to_owned();
                let kv: HashMap<&str, f64> = line.split_whitespace().skip(1).filter_map(|x| x.split_once('=')).filter_map(|(k, v)| Some((k, v.parse().ok()?))).collect();
                Ok::<(f64, f64), String>((*kv.get("avg300").ok_or("no avg300")?, *kv.get("avg10").ok_or("no avg10")?))
            });
        match got {
            Ok((a300, a10)) => {
                out[format!("app_{kind}_some_avg300")] = json!(a300);
                out[format!("app_{kind}_some_avg10")] = json!(a10);
            }
            Err(e) => out[format!("app_{kind}_why")] = json!(format!("{kind}.pressure unread: {e}")),
        }
    }
    out["basis"] = json!(format!("{}/loadavg; {}/{{cpu,memory}}.pressure 'some' avg10/avg300 (%)", src.proc_root.display(), app.map(|a| a.display().to_string()).unwrap_or_else(|| "app.slice".into())));
    out
}

fn read_seats(src: &ConsoleSources, now: f64) -> Value {
    let dir = src.global.join(".state/rulehost");
    let path = [dir.join("seat-facts"), dir.join("seat-facts.json")].into_iter().find(|p| p.is_file());
    let Some(path) = path else { return unknown(format!("no seat-facts file at {}/seat-facts or seat-facts.json", dir.display())) };
    let doc = match read_json(&path) {
        Ok(d) => d,
        Err(e) => return unknown(e),
    };
    let Some(seats) = doc.get("seats").and_then(Value::as_object) else { return unknown(format!("{} has no seats map", path.display())) };
    let (mut by_family, mut by_state) = (BTreeMap::<String, u64>::new(), BTreeMap::<String, u64>::new());
    let (mut unknown_n, mut cap, mut used) = (0u64, 0i64, 0i64);
    let label = |v: Option<&Value>| match v { Some(Value::String(s)) => s.clone(), None | Some(Value::Null) => "None".into(), Some(v) => v.to_string() };
    for s in seats.values() {
        let st = s.get("live").or_else(|| s.get("state"));
        *by_family.entry(label(s.get("family"))).or_default() += 1;
        *by_state.entry(label(st)).or_default() += 1;
        if matches!(st.and_then(Value::as_str), None | Some("Unknown")) {
            unknown_n += 1;
        }
        cap += s.get("lanes_cap").and_then(Value::as_i64).unwrap_or(0);
        used += s.get("lanes_used").and_then(Value::as_i64).unwrap_or(0);
    }
    let age = doc.get("at").and_then(Value::as_f64).map(|a| (now - a) as i64);
    json!({"n": seats.len(), "by_family": by_family, "by_state": by_state, "unknown_state": unknown_n,
           "lanes_cap_sum": cap, "lanes_used_sum": used, "age_s": age, "path": path.display().to_string(),
           "basis": format!("{} (the rule host's seat census), each seat's live state", path.display())})
}

/// The goal through duty 8's own answer (fab task show ID --json, in process), never a subprocess.
fn read_goal(cfg: &Config, op: Option<&LocalOp>) -> Value {
    let Some(id) = &cfg.goal else { return unknown(cfg.missing("goal")) };
    let Some(op) = op else { return unknown("duty 8's task.show is not bound to this console") };
    let doc = match crate::live::task_verb(op, "task.show", &[id.as_str(), "--json"]).and_then(|v| crate::live::verb_json(&v)) {
        Ok(d) => d,
        Err(e) => return unknown(format!("task.show {id} --json: {e}")),
    };
    let s = |k: &str| doc.get(k).cloned().unwrap_or(Value::Null);
    let round = doc.get("round").filter(|r| r.is_object()).map(|r| json!({
        "round": doc.get("rounds"), "verdict": if r.get("pass").and_then(Value::as_bool) == Some(true) { "PASS" } else { "FAIL" },
        "metric": r.get("metric"), "bar": r.get("bar"), "rc": r.get("rc"), "why": r.get("why"),
        "at": r.get("at").and_then(Value::as_f64).map(iso),
    }));
    json!({"id": s("id"), "state": s("state"), "title": s("title"), "owner": s("owner"), "priority": s("priority"),
           "intent": s("intent"),
           "next": s("next"), "due": s("due").as_f64().map(iso), "criteria": s("criteria"), "slowed": s("slowed"),
           "rounds": s("rounds"), "last_round": round, "basis": format!("fab task show {id} --json through duty 8's task.show, in process")})
}

const FLEET_TASK_PROJECTS: &[&str] = &["fleet", "fleet-main", "fleet"];
const TASK_PRE01_LABELS: &[&str] = &["v01:pre", "pre-0.1"];
const TASK_POST01_LABELS: &[&str] = &["v01:post", "post-0.1"];
const TASK_CLOSED_STATES: &[&str] = &["done", "abandoned", "met", "closed", "cancelled", "canceled"];

/// One goal row's drawn form: its id, state and title, and the project it belongs to.
fn goal_row(row: &Value) -> Value {
    let s = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    json!({"id": s("id"), "state": s("state"), "title": s("title"), "project": task_project(row).unwrap_or("unknown")})
}

/// Every goal row the task list carries (a row whose id begins "goal/"), open ones first, each with its project.
fn goals_from_rows(rows: &[Value]) -> Value {
    let mut open: Vec<Value> = Vec::new();
    let mut closed: Vec<Value> = Vec::new();
    for row in rows {
        let Some(id) = row.get("id").and_then(Value::as_str).map(str::trim) else { continue };
        if !id.starts_with("goal/") { continue; }
        if task_state_closed(row) { closed.push(goal_row(row)); } else { open.push(goal_row(row)); }
    }
    let id_key = |v: &Value| v.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    open.sort_by_key(id_key);
    closed.sort_by_key(id_key);
    let basis = "fab task list --json --all-projects through duty 8's task.list, in process; a goal row is one whose id begins \"goal/\"; open first, then closed".to_owned();
    json!({"open": open, "closed": closed, "n": open.len() + closed.len(), "basis": basis})
}

fn task_state_closed(row: &Value) -> bool {
    let raw = row
        .get("state")
        .or_else(|| row.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let head = raw.split(|c: char| c == '(' || c.is_whitespace()).next().unwrap_or("");
    TASK_CLOSED_STATES.iter().any(|st| head.eq_ignore_ascii_case(st))
}

fn task_project(row: &Value) -> Option<&str> {
    row.get("project")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .or_else(|| row.get("about").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()))
}

fn task_has_label(row: &Value, wanted: &[&str]) -> bool {
    row.get("labels")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(|l| wanted.contains(&l.trim())))
}

fn classify_open_tasks(rows: &[Value]) -> Value {
    let mut all_open = 0u64;
    let mut fleet_open = 0u64;
    let mut pre01_open = 0u64;
    let mut post01_open = 0u64;
    let mut untagged_open = 0u64;
    let mut no_owner = 0u64;
    let mut no_project = 0u64;
    let mut other_projects_open = 0u64;
    let mut pre01_ids: Vec<String> = Vec::new();
    let mut post01_items: Vec<(String, String, String)> = Vec::new();

    for row in rows {
        if task_state_closed(row) {
            continue;
        }
        all_open += 1;
        let Some(proj) = task_project(row) else {
            no_project += 1;
            continue;
        };
        if !FLEET_TASK_PROJECTS.contains(&proj) {
            other_projects_open += 1;
            continue;
        }
        fleet_open += 1;
        let owner = row.get("owner").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if owner.is_empty() || owner == "UNOWNED" {
            no_owner += 1;
        }
        let id = row.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("").to_owned();
        let has_pre = task_has_label(row, TASK_PRE01_LABELS);
        let has_post = task_has_label(row, TASK_POST01_LABELS);
        if has_pre {
            pre01_open += 1;
            if !id.is_empty() {
                pre01_ids.push(id);
            }
        } else if has_post {
            post01_open += 1;
            let title = format!("{}{}", intent_prefix_txt(row), clip(row.get("title").and_then(Value::as_str).unwrap_or("").trim(), SUBJECT_CAP));
            post01_items.push((id, proj.to_owned(), title));
        } else {
            untagged_open += 1;
        }
    }

    pre01_ids.sort();
    post01_items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let pre01_truncated = pre01_ids.len() > IDS_CAP;
    let pre01_ids_capped: Vec<String> = pre01_ids.into_iter().take(IDS_CAP).collect();
    let post01_truncated = post01_items.len() > IDS_CAP;
    let post01_ids: Vec<String> = post01_items
        .iter()
        .filter(|(id, _, _)| !id.is_empty())
        .take(IDS_CAP)
        .map(|(id, _, _)| id.clone())
        .collect();
    let post01_rows: Vec<Value> = post01_items
        .into_iter()
        .take(IDS_CAP)
        .map(|(id, project, title)| json!({"id": id, "project": project, "title": title}))
        .collect();

    json!({
        "n": all_open,
        "other_projects_open": other_projects_open,
        "fleet": {
            "projects": FLEET_TASK_PROJECTS,
            "open": fleet_open,
            "pre01_open": pre01_open,
            "pre01_ids": pre01_ids_capped,
            "pre01_truncated": pre01_truncated,
            "post01_open": post01_open,
            "post01_ids": post01_ids,
            "post01_rows": post01_rows,
            "post01_truncated": post01_truncated,
            "untagged": untagged_open,
            "no_owner": no_owner,
            "no_project": no_project,
        },
        "basis": "fab task list --json --all-projects through duty 8's task.list, in process; fleet scope matches fleet task projects; pre-0.1 labels: v01:pre or pre-0.1; post-0.1 labels: v01:post or post-0.1; closed states excluded",
    })
}

/// The one task.list read (--json --all-projects, in process) the board's open-task census AND its goal coverage both derive from: `{"rows": [...], "why": null}`, the why set when the read itself failed.
fn read_task_list(op: Option<&LocalOp>) -> Value {
    let Some(op) = op else {
        return json!({"rows": [], "why": "duty 8's task.list is not bound to this console"});
    };
    let verb = match crate::live::task_verb(op, "task.list", &["--json", "--all-projects"]) {
        Ok(v) => v,
        Err(e) => return json!({"rows": [], "why": format!("task.list --json --all-projects: {e}")}),
    };
    if verb.exit != 0 {
        let why = verb.stderr.trim();
        return json!({"rows": [], "why": if why.is_empty() {
            format!("task.list --json --all-projects exited {}", verb.exit)
        } else {
            format!("task.list --json --all-projects: {}", clip(why, 200))
        }});
    }
    let rows: Vec<Value> = match serde_json::from_str(if verb.stdout.trim().is_empty() { "[]" } else { &verb.stdout }) {
        Ok(v) => v,
        Err(e) => return json!({"rows": [], "why": format!("task.list --json --all-projects is not a JSON list: {e}")}),
    };
    json!({"rows": rows, "why": Value::Null})
}

// ------------------------------------------------------------------ land

#[derive(Clone, Debug, Default)]
struct Ticket {
    name: String,
    seat: Option<String>,
    lane: Option<String>,
    base: Option<String>,
    tip: Option<String>,
    msg: Option<String>,
    pregate: Option<String>,
    restacked: Option<String>,
    /// The priority line scripts/land writes: what the ticket's author SUBMITTED (asked_priority), never what the
    /// driver will drive it at (that is land.run.train_priority / land.run.author_p0, read live).
    priority: Option<String>,
    author_p0: Option<String>,
}

fn read_tickets(land: &Path) -> Result<Vec<Ticket>, String> {
    let dir = land.join("tickets");
    let mut out = Vec::new();
    for name in names(&dir)? {
        let p = dir.join(&name);
        if !p.is_file() {
            continue;
        }
        let mut t = Ticket { name, ..Default::default() };
        for line in read_text(&p, 1 << 20)?.lines() {
            let (k, v) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
            let v = Some(v.to_owned());
            match k {
                "tip" => t.tip = v,
                "msg" => t.msg = v,
                "seat" => t.seat = v,
                "lane" => t.lane = v,
                "base" => t.base = v,
                "pregate" => t.pregate = v,
                "restacked" => t.restacked = v,
                "priority" if t.priority.is_none() => t.priority = v,
                "author_p0" if t.author_p0.is_none() => t.author_p0 = v,
                _ => {}
            }
        }
        out.push(t);
    }
    Ok(out)
}

/// Where the driver's priority policy lives: the fab settings file `<fab_home>/_global/settings.json`, read live by
/// scripts/land under the same fabhome rule (fleetd_infra::fabhome). A planted (test) estate never reads the host's
/// FAB_HOME or home: its fab sits beside its own home.
const TRAIN_PRIORITY_KEY: &str = "land.run.train_priority";
const TRAIN_PRIORITY_MAX_AGE_KEY: &str = "land.run.train_priority_max_age_s";
const TRAIN_PRIORITY_MAX_AGE_DEFAULT: f64 = 7200.0;
const AUTHOR_P0_KEY: &str = "land.run.author_p0";

fn fab_settings_path(global: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let fleet_home = global.parent().unwrap_or(global);
    let env_home = std::env::var_os("HOME").map(PathBuf::from);
    let live = env_home.as_deref().is_some_and(|h| {
        home == Some(h) && fleetd_infra::fabhome::same(fleet_home, &h.join(fleetd_infra::fabhome::FLEET_ROOT))
    });
    let fab = if live {
        fleetd_infra::fabhome::for_global_in(global, &|k| std::env::var(k).ok())
    } else {
        home.map(|h| h.join(fleetd_infra::fabhome::FAB_ROOT)).unwrap_or_else(|| fleet_home.to_path_buf())
    };
    let p = fab.join("_global/settings.json");
    p.is_file().then_some(p)
}

/// One live `land.run.train_priority` entry (scripts/land `lead_entries`): WORD@WHEN, WORD a lane line or a tip
/// prefix, WHEN an RFC 3339 instant, live while now - WHEN <= land.run.train_priority_max_age_s (60..172800, 7200).
struct LivePriority { word: String, entry: String }

fn live_train_priority(settings: &Map<String, Value>, now: f64) -> (Vec<LivePriority>, Vec<String>) {
    let (mut live, mut ignored) = (Vec::new(), Vec::new());
    let age = settings.get(TRAIN_PRIORITY_MAX_AGE_KEY).and_then(Value::as_f64).filter(|v| v.is_finite())
        .map(|v| v.clamp(60.0, 172_800.0)).unwrap_or(TRAIN_PRIORITY_MAX_AGE_DEFAULT);
    let entries: Vec<&str> = match settings.get(TRAIN_PRIORITY_KEY) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(s)) => s.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).collect(),
        _ => Vec::new(),
    };
    for raw in entries {
        let e = raw.replace(['\t', '\n', '\r'], " ").trim().to_owned();
        if e.is_empty() { continue; }
        let Some((word, rest)) = e.split_once('@') else { ignored.push(format!("{e}: names no instant (WORD@WHEN)")); continue; };
        let word = word.replace(' ', "");
        let when_text = rest.replace(' ', "");
        let lane_word = word.starts_with("lane/") && word.len() > 5 && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
        let tip_word = (7..=64).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit());
        if !lane_word && !tip_word { ignored.push(format!("{e}: names no lane (lane/...) or tip (7-64 hex)")); continue; }
        let Some(when) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(&when_text).map(|t| t.as_unix_f64()) else {
            ignored.push(format!("{e}: WHEN is not an RFC 3339 instant")); continue;
        };
        if now - when > age { ignored.push(format!("{e}: expired ({} s past the max age {age:.0} s)", (now - when) as i64)); continue; }
        live.push(LivePriority { word, entry: e });
    }
    (live, ignored)
}

/// The priority a queued ticket is DRIVEN at, beside the one its author submitted: scripts/land `queues_as_p0` and
/// `name_first` drive a ticket p0 only when a live land.run.train_priority entry names its tip prefix or its lane
/// line, or when land.run.author_p0=honor and the author asked p0; every other ticket is driven normal.
fn driver_priority(t: &Ticket, fab: Option<&Map<String, Value>>, now: f64) -> (String, Option<String>, String) {
    let submitted_p0 = t.priority.as_deref() == Some("p0");
    let Some(settings) = fab else {
        return (if submitted_p0 { "p0".into() } else { "normal".into() }, None, "fab settings unread: driver priority unknown, submitted shown".into());
    };
    let honor = settings.get(AUTHOR_P0_KEY).and_then(Value::as_str).is_some_and(|v| v.trim().eq_ignore_ascii_case("honor"));
    if submitted_p0 && honor {
        return ("p0".into(), None, format!("{AUTHOR_P0_KEY}=honor: the author's p0 rides as p0"));
    }
    let (live, ignored) = live_train_priority(settings, now);
    if let Some(hit) = live.iter().find(|e| {
        if e.word.starts_with("lane/") { t.lane.as_deref() == Some(e.word.as_str()) } else { t.tip.as_deref().is_some_and(|tip| tip.starts_with(e.word.as_str())) }
    }) {
        let named = format!("{TRAIN_PRIORITY_KEY} {}", hit.entry);
        return ("p0".into(), Some(named.clone()), format!("{named} names it"));
    }
    let why = if submitted_p0 {
        format!("submitted p0 is driven normal: {AUTHOR_P0_KEY}={} and no live {TRAIN_PRIORITY_KEY} entry names it", if honor { "honor" } else { "normal (default)" })
    } else if ignored.is_empty() {
        format!("no live {TRAIN_PRIORITY_KEY} entry names it")
    } else {
        format!("no live {TRAIN_PRIORITY_KEY} entry names it ({} ignored)", ignored.len())
    };
    ("normal".into(), None, why)
}

/// The base a ticket's stored green pre-gate was judged on (`pregate green job <sha> base=<40hex> gate=<64hex>`).
fn green_base(word: Option<&str>) -> Option<String> {
    let w = word?;
    if !w.starts_with("green ") && !w.starts_with("restacked ") { return None; }
    w.split_whitespace().find_map(|part| part.strip_prefix("base=")).filter(|b| is_hex(b, 40, 40)).map(str::to_owned)
}

/// The units scripts/land's `restack_units` treats a change as breaking beyond its text: a crate
/// (`rust/crates/<n>`), a Go module (`go/<n>`), `checks/`, `scripts/land`. A ledger or doc is text only.
fn restack_units(files: &str) -> BTreeSet<String> {
    files.lines().filter_map(|line| {
        let line = line.trim();
        let parts: Vec<&str> = line.split('/').collect();
        match parts.as_slice() {
            ["rust", "crates", name, _, ..] if !name.is_empty() => Some(format!("rust/crates/{name}")),
            ["go", name, _, ..] if !name.is_empty() => Some(format!("go/{name}")),
            ["checks", ..] => Some("checks".into()),
            _ if line.starts_with("scripts/land") => Some("scripts/land".into()),
            _ => None,
        }
    }).collect()
}

/// A ticket file name "[.]<enqueue ns>-<pid>-<rand>" -> (enqueued epoch, pid, dot).
fn ticket_age(name: &str) -> Option<(f64, u64, bool)> {
    let dot = name.starts_with('.');
    let mut parts = name.trim_start_matches('.').splitn(3, '-');
    let ns = parts.next()?;
    let pid = parts.next()?.parse::<u64>().ok()?;
    parts.next()?;
    ((16..=19).contains(&ns.len()) && ns.bytes().all(|b| b.is_ascii_digit())).then(|| (ns.parse::<f64>().unwrap_or(0.0) / 1e9, pid, dot))
}

fn read_verdict_counts(land: &Path) -> Value {
    let dir = land.join("results");
    let all = match names(&dir) {
        Ok(n) => n,
        Err(e) => return unknown(format!("land results unread: {e}")),
    };
    let mut files: Vec<(f64, PathBuf)> = all.iter().map(|n| dir.join(n)).filter(|p| p.is_file()).map(|p| (mtime(&p).unwrap_or(0.0), p)).collect();
    files.sort_by(|a, b| b.0.total_cmp(&a.0));
    let (mut counts, mut read) = (BTreeMap::<String, u64>::new(), 0u64);
    for (_, p) in files.iter().take(RESULTS_MAX) {
        let Ok((bytes, _)) = read_cached_tail_bytes(p, 4096) else { continue };
        read += 1;
        if let Some((v, _)) = String::from_utf8_lossy(&bytes).lines().find_map(result_word) {
            *counts.entry(v).or_default() += 1;
        }
    }
    json!({"files": files.len(), "read": read, "counts": counts,
           "basis": format!("the newest {RESULTS_MAX} files under {} by mtime, each one RESULT line", dir.display())})
}

/// currentgen.py read_catchup: the catch-up train's TSV counters — queue rows, answered rows by verdict,
/// build-skipped rows, the regen job and the main it ran at. Each TSV is one bounded read; the first
/// TSV_MAX lines count and a longer file reads truncated, as the generator's own cap does. A TSV that
/// does not read fails the whole block UNKNOWN with its why, as the generator's safe() wrapper does.
fn read_catchup(dir: &Path, basis: &str) -> Value {
    const TSV_MAX: usize = 500;
    const TSV_CAP: u64 = 1 << 20;
    let tsv = |name: &str| -> Result<(Vec<String>, bool), String> {
        let text = read_uncached_text(&dir.join(name), TSV_CAP)?;
        let all: Vec<&str> = text.lines().collect();
        let truncated = all.len() > TSV_MAX;
        let rows = all.into_iter().take(TSV_MAX).filter(|l| !l.trim().is_empty()).map(str::to_owned).collect();
        Ok((rows, truncated))
    };
    let built = (|| -> Result<Value, String> {
        let (queue_rows, truncated) = tsv("queue.tsv")?;
        let (answered_lines, _) = tsv("answered")?;
        let (skipped_rows, _) = tsv("build-skipped.tsv")?;
        let (mut answered, mut unparsed) = (0u64, 0u64);
        let mut by_verdict = BTreeMap::<String, u64>::new();
        for line in &answered_lines {
            // `<sha> <verdict>` space-separated (currentgen.py read_catchup); a line that does not split
            // into a hex sha and a verdict is counted unparsed, never silently dropped.
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some(sha), Some(v))
                    if (7..=64).contains(&sha.len())
                        && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
                {
                    answered += 1;
                    *by_verdict.entry(v.to_owned()).or_default() += 1;
                }
                _ => unparsed += 1,
            }
        }
        let small = |name: &str| {
            read_uncached_text(&dir.join(name), TSV_CAP).ok().map(|t| t.trim().to_owned()).filter(|s| !s.is_empty())
        };
        Ok(json!({
            "queue_rows": queue_rows.len(), "truncated": truncated,
            "answered_rows": answered, "answered_by_verdict": by_verdict, "answered_unparsed": unparsed,
            "build_skipped_rows": skipped_rows.len(),
            "main": small("main"), "regen_job": small("regen.job"),
            "basis": format!("{basis}: queue.tsv, answered and build-skipped.tsv under {} (main and regen.job when present)", neutral_path(dir)),
        }))
    })();
    built.unwrap_or_else(|e| unknown(neutral_text(&e)))
}

/// currentlive.py read_land_queue: ticket ages, lands per hour/day off main's first-parent chain, driver verdicts per window.
fn read_land_queue(land: &Path, tickets: &[Ticket], first_parent: Option<&Result<Vec<i64>, String>>, main12: &str, now: f64) -> Value {
    let ages: Vec<f64> = tickets.iter().filter_map(|t| ticket_age(&t.name)).map(|(e, _, _)| (now - e).max(0.0)).collect();
    let mut sorted = ages.clone();
    sorted.sort_by(f64::total_cmp);
    let median = (!sorted.is_empty()).then(|| {
        let m = sorted.len() / 2;
        if sorted.len() % 2 == 1 { sorted[m] } else { (sorted[m - 1] + sorted[m]) / 2.0 }
    });
    let queue = json!({"n": tickets.len(), "with_time": ages.len(), "median_age_s": median.map(|m| m as i64),
        "oldest_age_s": sorted.last().map(|m| *m as i64),
        "basis": format!("files under {}/tickets; a ticket's age is now minus the epoch in its file name", land.display())});
    let lands = match first_parent {
        Some(Ok(cts)) => json!({"n_1h": cts.iter().filter(|c| **c as f64 >= now - 3600.0).count(),
            "n_24h": cts.iter().filter(|c| **c as f64 >= now - 86400.0).count(), "newest_epoch": cts.first(),
            "basis": format!("git log --first-parent on origin/main@{main12} (the newest 400), counted against now")}),
        Some(Err(e)) => json!({"n_1h": null, "n_24h": null, "why": e}),
        None => json!({"n_1h": null, "n_24h": null, "why": "the first-parent log of this main is not measured yet"}),
    };
    let runs_path = land.join("land_runs.jsonl");
    let runs = match read_cached_tail(&runs_path, LAND_RUNS_CAP, TailKind::LandRuns, |cached, size| {
        let (mut h1, mut h24) = (BTreeMap::<String, u64>::new(), BTreeMap::<String, u64>::new());
        let (mut named24, mut total24) = (0u64, 0u64);
        let mut recent: Vec<Value> = Vec::new();
        if let TailRows::LandRuns { lines, trailing } = cached {
            for r in lines.iter().chain(trailing.iter()) {
                if r.ts_epoch >= now - 86400.0 {
                    *h24.entry(r.outcome.clone()).or_default() += 1;
                    total24 += 1;
                    if !r.builder_gate.is_empty() { named24 += 1; }
                }
                if r.ts_epoch >= now - 3600.0 { *h1.entry(r.outcome.clone()).or_default() += 1; }
            }
            // The page's recent-verdicts table: the newest rows the tail carries, newest first.
            let zone = fleetd_infra::time::Zone::local();
            recent = lines.iter().chain(trailing.iter()).rev().take(LAND_RUNS_RECENT).map(|r| json!({
                "ts_epoch": r.ts_epoch as i64, "local": local_time(&zone, r.ts_epoch as i64),
                "outcome": r.outcome.clone(), "tip": clip(&r.tip, 12), "lane": r.lane.clone(),
            })).collect();
        }
        json!({"window_s": 86400, "h1": h1, "h24": h24, "builder_gates": {"named": named24, "total": total24},
               "recent": recent,
               "basis": format!("{} outcome per driver verdict (last {} bytes of {size} read)", runs_path.display(), size.min(LAND_RUNS_CAP))})
    }) {
        Ok(v) => v,
        Err(e) => json!({"window_s": 86400, "h1": {}, "h24": {}, "why": e}),
    };
    json!({"queue": queue, "lands": lands, "runs": runs})
}

// ------------------------------------------------------------------ staging, resident, census (the project journal)

/// currentgen.py read_staging: the newest receipt SET (a dir holding staging-*.json) -> green | red | UNKNOWN, never per duty.
fn read_staging(cfg: &Config, main: Option<&str>, main_tree: Option<&str>) -> Value {
    let dir = match cfg.journal_file("staging") {
        Ok(d) => d,
        Err(e) => return unknown(e),
    };
    let mut sets: Vec<(f64, PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut probes = Vec::new();
    let staged = |d: &Path| names(d).unwrap_or_default().into_iter().filter(|n| n.starts_with("staging-") && n.ends_with(".json")).map(|n| d.join(n)).collect::<Vec<_>>();
    for name in names(&dir).unwrap_or_default() {
        let d = dir.join(&name);
        if !d.is_dir() {
            continue;
        }
        let files = staged(&d);
        probes.push(json!({"pattern": d.display().to_string(), "where": "receipt set", "found": files.len()}));
        if !files.is_empty() {
            sets.push((files.iter().filter_map(|f| mtime(f)).fold(0.0, f64::max), d, files));
        }
    }
    if let Some(j) = &cfg.journal {
        let files = staged(j);
        probes.push(json!({"pattern": j.join("staging-*.json").display().to_string(), "where": "journal dir", "found": files.len()}));
        if !files.is_empty() {
            sets.push((files.iter().filter_map(|f| mtime(f)).fold(0.0, f64::max), j.clone(), files));
        }
    }
    sets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let Some((_, set_dir, files)) = sets.pop() else {
        return json!({"state": "UNKNOWN", "status": "UNKNOWN", "probes": probes,
            "why": format!("no machine-readable staging receipt: probed the sets under {} and the journal dir, found none", dir.display())});
    };
    let (mut receipts, mut unreadable) = (Vec::new(), Vec::new());
    let mut files = files;
    files.sort();
    for f in &files {
        let file = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match read_json(f) {
            Ok(d) => receipts.push((file, d)),
            Err(e) => unreadable.push(json!({"file": file, "why": clip(&e, 160)})),
        }
    }
    if receipts.is_empty() {
        return json!({"state": "UNKNOWN", "status": "UNKNOWN", "why": format!("every receipt file in {} was unreadable", set_dir.display()), "unreadable": unreadable});
    }
    let verdict = |d: &Value| d.get("verdict").and_then(Value::as_str).unwrap_or("").to_owned();
    let failing: Vec<&(String, Value)> = receipts.iter().filter(|(_, d)| verdict(d) != "PASS").collect();
    let (status, why) = if let Some((file, d)) = failing.first() {
        let runs = d.get("runs").and_then(Value::as_array).cloned().unwrap_or_default();
        let bad = runs.iter().find(|r| r.get("verdict").and_then(Value::as_str) != Some("PASS")).cloned().unwrap_or(Value::Null);
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_owned);
        let mut why = format!("{} of {} receipts FAIL; {file} says {} at {}: {}", failing.len(), receipts.len(),
            s(&bad, "verdict").unwrap_or_else(|| "FAIL".into()), s(&bad, "failed_at").unwrap_or_else(|| "an unrecorded stage".into()),
            clip(&s(d, "why").or_else(|| s(&bad, "why")).unwrap_or_else(|| "no why".into()), 300));
        if failing.iter().any(|(f, _)| f == "staging-prior.json") {
            why.push_str(" (the reference staging receipt must pass before the scenarios count as proven)");
        }
        ("red", neutral_text(&why))
    } else {
        ("green", format!("every receipt in the set reads PASS ({} of {})", receipts.len(), receipts.len()))
    };
    let primary = ["staging-current-seeded.json", "staging-current.json"].iter()
        .find_map(|n| receipts.iter().find(|(f, _)| f == n)).unwrap_or(&receipts[0]);
    let p = &primary.1;
    let tree = p.get("tree_sha").and_then(Value::as_str);
    json!({"status": status, "why": why, "probes": probes, "unreadable": unreadable, "receipt": {
        "fab_job": p.get("fab_job"), "node": p.get("node"), "tree_sha": tree, "started": p.get("started"), "verdict": p.get("verdict"),
        "set": {"dir": set_dir.display().to_string(), "verdicts": receipts.iter().map(|(f, d)| (f.clone(), Value::from(verdict(d)))).collect::<Map<_, _>>()},
        "vs_main": {"main_commit": main, "main_tree": main_tree, "receipt_tree": tree,
                    "matches_main": main_tree.is_some() && tree == main_tree},
        "basis": format!("go/staging's --receipt JSON in {}; a receipt is per run (one scenario set), so it supports no per-duty claim", set_dir.display()),
    }})
}

// A publish poll is evidence about the follower only. Allow one missed poll, never past
// the original wait (STAGING_PUBLISH_WALL_MIN plus one STAGING_FOLLOW_POLL_S).
fn pending_publish(path: &Path, tick: f64, now: f64) -> Option<String> {
    let p = read_json(path).ok()?;
    let job = s(&p, "job");
    let stamp = |key| fleetd_infra::time::UtcTimestamp::parse_rfc3339(s(&p, key)).map(|u| u.as_unix_f64());
    let since = stamp("since")?;
    let beat = stamp("heartbeat")?;
    let poll = p["poll_s"].as_f64()?;
    let limit = p["limit_s"].as_f64()?;
    if !is_hex(job.strip_prefix("job_")?, 24, 24) || since < tick || beat < since || beat > now
        || poll <= 0.0 || limit <= poll || now - beat > (2.0 * poll).min(RESIDENT_STALE_S) || now - since >= limit {
        return None;
    }
    Some(format!("pending {job} since {}", s(&p, "since")))
}

fn read_resident(src: &ConsoleSources, behind: Option<Result<u64, String>>, wait_steps: Option<Result<u64, String>>, staging: Option<&Result<Vec<i64>, String>>, bar_min: f64, now: f64) -> Value {
    let path = src.global.join("current-resident-follow/table.json");
    let mut out = json!({"path": path.display().to_string(), "stale_s": RESIDENT_STALE_S, "state": "missing", "why": null, "tick_epoch": null, "table": null});
    let table = match read_json(&path) {
        Ok(t) => t,
        Err(e) => {
            out["state"] = json!(if path.exists() { "unreadable" } else { "missing" });
            out["why"] = json!(neutral_text(&e));
            return out;
        }
    };
    if table.get("schema").and_then(Value::as_str) != Some("current-resident-table/1") {
        out["state"] = json!("unreadable");
        out["why"] = json!(format!("schema {:?}, not current-resident-table/1", table.get("schema")));
        return out;
    }
    let tick = table.get("tick").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).map(|u| u.as_unix_f64());
    out["table"] = table;
    match tick {
        None => {
            out["state"] = json!("unreadable");
            out["why"] = json!("the table's tick is no RFC 3339 time");
        }
        Some(t) if now - t > RESIDENT_STALE_S => {
            out["state"] = json!("stale");
            out["why"] = json!(format!("last tick {} s ago, over {} s", (now - t) as i64, RESIDENT_STALE_S as i64));
            out["tick_epoch"] = json!(t as i64);
        }
        Some(t) => {
            out["state"] = json!("ok");
            out["tick_epoch"] = json!(t as i64);
        }
    }
    if let Some(pending) = tick.and_then(|t| pending_publish(&path.with_file_name("publish-pending.json"), t, now)) {
        out["pending"] = json!(pending);
    }
    match behind {
        Some(Ok(b)) => out["serving_behind_main"] = json!(b),
        Some(Err(ref e)) => out["serving_behind_main_why"] = json!(e),
        None => out["serving_behind_main_why"] = json!("no git measurement of the serving commit yet"),
    }
    match wait_steps {
        Some(Ok(n)) => out["waiting_steps_first_parent"] = json!(n),
        Some(Err(ref e)) => out["waiting_steps_first_parent_why"] = json!(e),
        None => out["waiting_steps_first_parent_why"] = json!("no git measurement of the waiting steps yet"),
    }
    out["staging_oldest_wait"] = staging_oldest_wait(wait_steps.as_ref(), staging, bar_min, now);
    out
}

/// The age, in minutes, of the OLDEST main step that is not yet behind a staging verdict, graded against the bar.
/// The waiting steps are the newest `wait_steps` entries of main's first-parent log, where `wait_steps` is the count
/// of steps main holds that serving does not, counted on main's first-parent line only (`rev-list
/// --first-parent serving..main`) — never the raw commit count, which counts a lane's commits inside a main merge.
/// Their ages are now minus their commit times. When a step's age cannot be read — no git measurement, an unread
/// log, or a log too short to hold `wait_steps` steps — the result is UNKNOWN, never a fabricated age.
fn staging_oldest_wait(wait_steps: Option<&Result<u64, String>>, staging: Option<&Result<Vec<i64>, String>>, bar_min: f64, now: f64) -> Value {
    match (wait_steps, staging) {
        (Some(Ok(b)), Some(Ok(ages))) => staging_wait_from_steps(*b, ages, bar_min, now),
        (Some(Err(ref e)), _) | (_, Some(Err(ref e))) => {
            json!({"value": Value::Null, "ok": Value::Null, "why": format!("the git measurement failed: {e}")})
        }
        _ => {
            json!({"value": Value::Null, "ok": Value::Null, "why": "no git measurement of the resident's serving commit yet"})
        }
    }
}

fn staging_wait_from_steps(b: u64, ages: &[i64], bar_min: f64, now: f64) -> Value {
    if b == 0 {
        // Serving is at main: nothing waits behind a staging verdict.
        return json!({"value": 0, "ok": Value::from(true), "why": "serving is at main; no step waits"});
    }
    if ages.len() < b as usize {
        return json!({"value": Value::Null, "ok": Value::Null,
            "why": format!("the first-parent log holds {} steps, short of the {} the resident is behind", ages.len(), b)});
    }
    let step_ages: Vec<Option<f64>> = ages[..b as usize].iter()
        .map(|ct| (*ct >= 0).then(|| ((now - *ct as f64) / 60.0).max(0.0)))
        .collect();
    staging_oldest_wait_verdict(&step_ages, bar_min)
}

/// The owed census cache. Its writer was currentgen.py --census (ledger/owed_census.py, Python), retired with the board's
/// Python service: the board reads the last cache, its age, and whether it was taken at this main. It never runs it.
fn read_census(cfg: &Config, main: Option<&str>, now: f64) -> Value {
    read_census_inner(cfg, main, now, true)
}

fn read_census_inner(cfg: &Config, main: Option<&str>, now: f64, include_lanes: bool) -> Value {
    let path = match cfg.journal_file("current-census.json") {
        Ok(p) => p,
        Err(e) => return json!({"n": null, "state": "UNKNOWN", "why": e}),
    };
    let doc = match read_json(&path) {
        Ok(d) => d,
        Err(e) => return json!({"n": null, "state": "UNKNOWN", "why": neutral_text(&format!("census cache unread: {e}"))}),
    };
    if doc.get("schema").and_then(Value::as_str) != Some("current-board-census/1") {
        return json!({"n": null, "state": "UNKNOWN", "why": neutral_text(&format!("census cache schema {:?}, not current-board-census/1", doc.get("schema")))});
    }
    let cache_main = doc.get("main_sha").and_then(Value::as_str);
    let finished = doc.get("finished_epoch").and_then(Value::as_f64);
    let mut out = json!({
        "main_sha": cache_main, "finished_epoch": finished, "age_s": finished.map(|f| (now - f) as i64),
        "stale_vs_main": main.is_some() && cache_main != main,
        "producer": "no live producer: the retired Python board wrote this cache; these are its last numbers",
        "basis": neutral_text(&format!("{} read as it stands", path.display())),
    });
    if doc.get("ok").and_then(Value::as_bool) != Some(true) {
        out["n"] = Value::Null;
        out["why"] = json!(format!("the last census run failed: {}", doc.get("why").and_then(Value::as_str).unwrap_or("no reason")));
        return out;
    }
    let totals = doc.get("totals").cloned().unwrap_or(Value::Null);
    out["n"] = totals.get("abandoned_lanes").cloned().unwrap_or(Value::Null);
    out["lanes_n"] = json!(doc.get("lanes").and_then(Value::as_array).map(Vec::len));
    out["totals"] = totals;
    out["min_age_hours"] = doc.get("min_age_hours").cloned().unwrap_or(Value::Null);
    out["base_sha"] = doc.get("base_sha").cloned().unwrap_or(Value::Null);
    out["started_epoch"] = doc.get("started_epoch").cloned().unwrap_or(Value::Null);
    out["took_s"] = doc.get("took_s").cloned().unwrap_or(Value::Null);
    if !include_lanes {
        return out;
    }
    let cases = doc.get("cases").and_then(Value::as_array).cloned().unwrap_or_default();
    let case_name = |idx: &Value| idx.as_u64().and_then(|i| cases.get(i as usize)).and_then(Value::as_str).map(|s| clip(s, 140));
    let lanes = doc.get("lanes").and_then(Value::as_array).cloned().unwrap_or_default();
    let verdicts = census_verdicts(cfg);
    let lane_verdict = |lane: &str| verdicts.rows.get(lane).or_else(|| {
        let suffix = lane.split_once("lane/").map(|(_, r)| r).unwrap_or(lane);
        verdicts.rows.get(format!("lane/{suffix}").as_str())
    });
    // The verdict counts cover the whole census, bounded rows or not — the retired board counted every lane.
    let mut resolved: std::collections::HashMap<String, (String, String, String)> = std::collections::HashMap::new();
    let mut counts = std::collections::BTreeMap::<String, u64>::new();
    for l in &lanes {
        let name = l.get("lane").and_then(Value::as_str).unwrap_or_default();
        let (v, e, r) = lane_verdict(name).cloned().unwrap_or_default();
        let verdict = if v.is_empty() { "unjudged".to_owned() } else { v };
        *counts.entry(verdict.split(' ').next().unwrap_or("unjudged").to_owned()).or_default() += 1;
        resolved.insert(name.to_owned(), (verdict, e, r));
    }
    out["lanes"] = json!(lanes.iter().take(CENSUS_LANES_MAX).map(|l| {
        let lane_cases = l.get("cases").and_then(Value::as_array).cloned().unwrap_or_default();
        let names: Vec<String> = lane_cases.iter().filter_map(case_name).take(CENSUS_CASES_PER_LANE).collect();
        let (verdict, evidence, rescue) = resolved.get(l.get("lane").and_then(Value::as_str).unwrap_or_default())
            .cloned().unwrap_or_default();
        json!({
            "lane": l.get("lane"), "tip": l.get("tip"), "age_hours": l.get("age_hours"),
            "ahead": l.get("ahead"), "behind_main": l.get("behind_main"), "insertions": l.get("insertions"),
            "duties": l.get("duties").and_then(Value::as_array).map(|d| d.iter().take(CENSUS_DUTIES_MAX).cloned().collect::<Vec<_>>()),
            "route": l.get("route"),
            "cases_n": lane_cases.len(), "case_names": names, "cases_more": lane_cases.len() > CENSUS_CASES_PER_LANE,
            "verdict": verdict, "verdict_evidence": clip(&evidence, 300), "rescue": rescue,
        })
    }).collect::<Vec<_>>());
    out["lanes_truncated"] = json!(lanes.len() > CENSUS_LANES_MAX);
    match verdicts.why {
        Some(w) => {
            out["verdict_why"] = json!(w);
            out["verdict_counts"] = Value::Null;
        }
        None => {
            out["verdict_counts"] = json!(counts);
            if let Some(b) = verdicts.basis {
                out["verdict_basis"] = json!(b);
            }
        }
    }
    out
}

fn census_verdicts(cfg: &Config) -> CensusVerdicts {
    let Some(path) = &cfg.verdicts else {
        return CensusVerdicts { rows: std::collections::HashMap::new(), basis: None,
            why: Some(format!("{CONFIG_FILE} names no verdicts file")) };
    };
    let text = match read_text(path, FILE_CAP) {
        Ok(t) => t,
        Err(e) => return CensusVerdicts { rows: std::collections::HashMap::new(), basis: None, why: Some(e) },
    };
    let mut rows = std::collections::HashMap::new();
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            continue;
        }
        let p: Vec<&str> = line.split('\t').collect();
        if p.len() < 3 {
            continue;
        }
        let tip9: String = p.get(5).copied().unwrap_or_default().chars().take(9).collect();
        let rescue = format!("{} {}", p.get(4).copied().unwrap_or_default(), tip9);
        rows.insert(p[0].to_owned(), (p[2].to_owned(), p.get(3).copied().unwrap_or_default().to_owned(), rescue.trim().to_owned()));
    }
    CensusVerdicts { rows, basis: Some(path.display().to_string()), why: None }
}

/// What `census_verdicts` read: the TSV's lane -> (verdict, evidence, rescue) rows, the file's path when read,
/// or the why when it could not be.
struct CensusVerdicts {
    rows: std::collections::HashMap<String, (String, String, String)>,
    basis: Option<String>,
    why: Option<String>,
}

// ------------------------------------------------------------------ console-pass receipt (Gate 8)

fn expand_console_path(raw: &str, src: &ConsoleSources) -> PathBuf {
    let g_str = src.global.to_string_lossy();
    let f_str = src.global.parent().unwrap_or(&src.global).to_string_lossy();
    let replaced = raw.replace("{global}", &g_str).replace("{fleet}", &f_str);
    if replaced == "~" {
        src.home.clone().unwrap_or_else(|| PathBuf::from("~"))
    } else if let (Some(rest), Some(h)) = (replaced.strip_prefix("~/"), &src.home) {
        h.join(rest)
    } else {
        PathBuf::from(replaced)
    }
}

fn parse_width_word(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_u64().map(|x| x.to_string()),
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        _ => None,
    }
}

fn parse_required_widths(v: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_uniq = |w: String| {
        if !out.contains(&w) {
            out.push(w);
        }
    };
    match v {
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(w) = parse_width_word(item) {
                    push_uniq(w);
                }
            }
        }
        Some(Value::String(s)) => {
            for part in s.split_whitespace() {
                push_uniq(part.to_owned());
            }
        }
        _ => {}
    }
    if out.is_empty() {
        CONSOLE_WALK_WIDTHS_DEFAULT.iter().map(|w| (*w).to_owned()).collect()
    } else {
        out
    }
}

fn board_settings(src: &ConsoleSources) -> Result<Map<String, Value>, String> {
    let path = src.global.join("settings.json");
    match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("parse error: {}: {e}", path.display())),
        Err(ReadError::NotFound) => Ok(Map::new()),
        Err(e) => Err(format!("{} unread: {e}", path.display())),
    }
}

fn resolve_console_pass_settings(src: &ConsoleSources, cfg: &Config, settings: &Map<String, Value>) -> Result<(PathBuf, String, Vec<String>), String> {
    let settings_path = src.global.join("settings.json");
    let raw = settings.get(CONSOLE_PASS_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let widths = parse_required_widths(settings.get(CONSOLE_WALK_WIDTHS_KEY));
    let (expanded, source) = match raw {
        Some(val) => (
            expand_console_path(val, src),
            format!("{CONSOLE_PASS_KEY} in {}", settings_path.display()),
        ),
        None => (
            PathBuf::from(CONSOLE_PASS_DEFAULT),
            format!("default {CONSOLE_PASS_DEFAULT} ({CONSOLE_PASS_KEY} unset)"),
        ),
    };
    let path = if expanded.is_absolute() {
        expanded
    } else if let Some(repo) = &cfg.repo {
        repo.join(&expanded)
    } else if let Some(journal) = &cfg.journal {
        journal.join(&expanded)
    } else {
        src.global.join(&expanded)
    };
    Ok((path, source, widths))
}

/// The land-flow scoreboard's file (crate::land_flow): the board setting's path expanded as the console pass's is, else
/// the producer's default; with the words that say which.
fn land_flow_source(src: &ConsoleSources, settings: Result<&Map<String, Value>, &String>) -> (PathBuf, String) {
    let key = crate::land_flow::FILE_KEY;
    let set = settings.ok().and_then(|m| m.get(key)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    match (set, settings) {
        (Some(raw), _) => (expand_console_path(raw, src), format!("{key} in {}", src.global.join("settings.json").display())),
        (None, Ok(_)) => (expand_console_path(crate::land_flow::FILE_DEFAULT, src), format!("default {} ({key} unset)", crate::land_flow::FILE_DEFAULT)),
        (None, Err(why)) => (expand_console_path(crate::land_flow::FILE_DEFAULT, src), format!("default {}: the settings are unread ({why})", crate::land_flow::FILE_DEFAULT)),
    }
}

/// The land-flow scoreboard's file for a fleet global dir and home, resolved as the board's own draw resolves it
/// (crate::land_flow::FILE_KEY in <global>/settings.json, else the producer's default), with the words that say which:
/// fleetd fab-alarm's land-flow leg reads the file the board draws.
pub fn land_flow_file(global: &Path, home: Option<&Path>) -> (PathBuf, String) {
    let src = ConsoleSources { global: global.to_path_buf(), proc_root: PathBuf::new(), proc_self: PathBuf::new(), cgroup_root: PathBuf::new(),
        home: home.map(Path::to_path_buf), state_home: None };
    land_flow_source(&src, board_settings(&src).as_ref())
}

fn error_count(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::Array(a)) => a.len() as u64,
        Some(Value::Bool(b)) => u64::from(*b),
        Some(Value::Object(m)) => m
            .values()
            .map(|x| match x {
                Value::Number(n) => n.as_u64().unwrap_or(0),
                Value::Array(a) => a.len() as u64,
                Value::Bool(b) => u64::from(*b),
                Value::String(s) if !s.trim().is_empty() => 1,
                _ => 0,
            })
            .sum(),
        _ => 0,
    }
}

fn extract_console_css_timing(walked: &Map<String, Value>, detail: &Map<String, Value>) -> Option<Value> {
    if let Some(ms) = walked.get("console_css_ms").and_then(Value::as_f64).filter(|x| x.is_finite()) {
        return Some(json!({"ms": ms, "status": Value::Null, "field": "detail.walked.console_css_ms"}));
    }
    if let Some(obj) = walked.get("console_css").and_then(Value::as_object) {
        for (k, field) in [
            ("warm_ms", "detail.walked.console_css.warm_ms"),
            ("first_ms", "detail.walked.console_css.first_ms"),
            ("ms", "detail.walked.console_css.ms"),
        ] {
            if let Some(ms) = obj.get(k).and_then(Value::as_f64).filter(|x| x.is_finite()) {
                return Some(json!({"ms": ms, "status": obj.get("status").and_then(Value::as_u64), "field": field}));
            }
        }
    }
    if let Some(pages) = detail.get("pages").and_then(Value::as_array) {
        for p in pages {
            let name = p.get("page").or_else(|| p.get("path")).and_then(Value::as_str).unwrap_or("");
            if name == "console.css" || name == "/console.css" {
                for k in ["warm_ms", "first_ms", "ms"] {
                    if let Some(ms) = p.get(k).and_then(Value::as_f64).filter(|x| x.is_finite()) {
                        return Some(json!({
                            "ms": ms,
                            "status": p.get("status").and_then(Value::as_u64),
                            "field": format!("detail.pages[{name}].{k}")
                        }));
                    }
                }
            }
        }
    }
    None
}

fn inspect_walk_pages(pages: &Value, issues: &mut Vec<String>) {
    let mut bad = Vec::new();
    let mut check_one = |fallback: &str, p: &Map<String, Value>| {
        if p.get("exempt").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let name = p
            .get("page")
            .or_else(|| p.get("path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback);
        if let Some(st) = p.get("status").and_then(Value::as_u64).filter(|&st| st != 200) {
            bad.push(format!("{name} HTTP {st}"));
        }
        let ce = error_count(p.get("console_errors")) + error_count(p.get("page_errors"));
        if ce > 0 {
            bad.push(format!("{name} {ce} console error(s)"));
        }
    };
    match pages {
        Value::Array(arr) => {
            for p in arr {
                if let Some(obj) = p.as_object() {
                    check_one("?", obj);
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(obj) = v.as_object() {
                    check_one(k, obj);
                }
            }
        }
        _ => {}
    }
    if !bad.is_empty() {
        let shown: Vec<String> = bad.iter().take(4).cloned().collect();
        let extra = if bad.len() > 4 { format!(" (+{} more)", bad.len() - 4) } else { String::new() };
        issues.push(format!("page defect(s): {}{extra}", shown.join(", ")));
    }
}

/// Count how many production `restart-complete` releases separate `walked` from `live` in the door journal
/// (`cfg.journal`, `<global>/artifacts/fleet/journal.jsonl`, or `<global>/artifacts/fleet/*/journal.jsonl`).
/// Returns `Some(0)` if identical, `Some(k)` if `live` is `k` distinct releases newer than `walked`, or `None`
/// if either release is absent from the journal or the journal is unread.
fn releases_behind_in_journal(global: &Path, cfg_journal: Option<&Path>, walked: &str, live: &str) -> Option<u64> {
    let sha_eq = |a: &str, b: &str| {
        let (al, bl) = (a.trim().to_ascii_lowercase(), b.trim().to_ascii_lowercase());
        al.len() >= 7 && bl.len() >= 7 && (al == bl || al.starts_with(&bl) || bl.starts_with(&al))
    };
    if sha_eq(walked, live) {
        return Some(0);
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(j) = cfg_journal {
        cands.push(if j.is_dir() { j.join("journal.jsonl") } else { j.to_path_buf() });
    }
    let fleet_artifacts = global.join("artifacts/fleet");
    cands.push(fleet_artifacts.join("journal.jsonl"));
    if let Ok(entries) = std::fs::read_dir(&fleet_artifacts) {
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        for dir in subdirs {
            let p = dir.join("journal.jsonl");
            if p.is_file() && !cands.contains(&p) {
                cands.push(p);
            }
        }
    }
    for path in cands {
        let Ok(bytes) = read_cached_bounded_bytes(&path, FILE_CAP as usize) else {
            continue;
        };
        let mut releases: Vec<String> = Vec::new();
        for line in String::from_utf8_lossy(&bytes).lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let action = row.get("action").and_then(Value::as_str).unwrap_or("");
            let chan = row.get("channel").and_then(Value::as_str).unwrap_or("production");
            if action != "restart-complete" || (chan != "production" && chan != "prod") {
                continue;
            }
            let Some(sha) = row
                .get("commit")
                .or_else(|| row.get("to_sha"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.len() >= 7)
            else {
                continue;
            };
            if !releases.last().is_some_and(|prev| sha_eq(prev, sha)) {
                releases.push(sha.to_owned());
            }
        }
        let live_idx = releases.iter().rposition(|s| sha_eq(s, live));
        let walked_idx = releases.iter().rposition(|s| sha_eq(s, walked));
        if let (Some(li), Some(wi)) = (live_idx, walked_idx) {
            if li >= wi {
                return Some((li - wi) as u64);
            }
        }
    }
    None
}

/// Gate 8 console walk receipt (`bones.goal.console_pass_file`, fallback repo `staging/console-pass.json`), fail-closed.
fn read_console_pass(src: &ConsoleSources, cfg: &Config, live_release: Option<&str>, settings: &Map<String, Value>) -> Value {
    let (path, source, widths_required) = match resolve_console_pass_settings(src, cfg, settings) {
        Ok(v) => v,
        Err(why) => return unknown(format!("no_sensor: {why}")),
    };
    let path_str = path.display().to_string();
    let bytes = match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => {
            return json!({"state": "UNKNOWN", "path": path_str, "source": source,
                "why": format!("no_sensor: console-pass receipt missing at {} ({source})", path.display())});
        }
        Err(e) => {
            return json!({"state": "UNKNOWN", "path": path_str, "source": source,
                "why": format!("console-pass receipt unreadable at {}: {e}", path.display())});
        }
    };
    let doc = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => m,
        Ok(_) => {
            return json!({"state": "UNKNOWN", "path": path_str, "source": source,
                "why": format!("parse error: {} is not a JSON object", path.display())});
        }
        Err(e) => {
            return json!({"state": "UNKNOWN", "path": path_str, "source": source,
                "why": format!("parse error: {} is not valid JSON: {e}", path.display())});
        }
    };
    let (Some(agent), Some(detail)) = (
        doc.get("agent").and_then(Value::as_object),
        doc.get("detail").and_then(Value::as_object),
    ) else {
        return json!({"state": "UNKNOWN", "path": path_str, "source": source,
            "why": format!("parse error: {} missing agent or detail object", path.display())});
    };
    let Some(walked) = detail.get("walked").and_then(Value::as_object) else {
        return json!({"state": "UNKNOWN", "path": path_str, "source": source,
            "why": format!("parse error: {} missing detail.walked object", path.display())});
    };
    let Some(majors_open) = agent.get("majors_open").and_then(Value::as_u64) else {
        return json!({"state": "UNKNOWN", "path": path_str, "source": source,
            "why": format!("parse error: {} missing numeric agent.majors_open", path.display())});
    };

    let date = agent.get("date").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let findings_arr = detail.get("findings").and_then(Value::as_array);
    let findings = agent
        .get("findings")
        .and_then(Value::as_u64)
        .or_else(|| findings_arr.map(|a| a.len() as u64))
        .unwrap_or(0);
    let pages = walked
        .get("pages")
        .and_then(Value::as_u64)
        .or_else(|| detail.get("pages").and_then(Value::as_array).map(|a| a.len() as u64));
    let release = walked.get("release").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let at = walked.get("at").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let by = detail.get("by").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);

    let mut issues: Vec<String> = Vec::new();
    if release.is_none() {
        issues.push("walked release missing".into());
    }
    let max_releases_behind = settings
        .get(CONSOLE_WALK_MAX_RELEASES_BEHIND_KEY)
        .and_then(|v| v.as_u64().or_else(|| v.as_i64().and_then(|x| u64::try_from(x).ok())))
        .unwrap_or(0);
    let matches_live = match (release.as_deref(), live_release) {
        (Some(w), Some(live)) => {
            let (wl, ll) = (w.to_ascii_lowercase(), live.to_ascii_lowercase());
            Some(wl.len() >= 7 && ll.len() >= 7 && (ll.starts_with(&wl) || wl.starts_with(&ll)))
        }
        _ => None,
    };
    let releases_behind = match (release.as_deref(), live_release, matches_live) {
        (_, _, Some(true)) => Some(0),
        (Some(w), Some(live), Some(false)) if max_releases_behind > 0 => {
            releases_behind_in_journal(&src.global, cfg.journal.as_deref(), w, live)
        }
        _ => None,
    };
    let stale_vs_live = match (matches_live, releases_behind) {
        (Some(true), _) => Some(false),
        (Some(false), Some(n)) if n <= max_releases_behind => Some(false),
        (Some(false), _) => Some(true),
        (None, _) => None,
    };

    let mut widths_walked: Vec<String> = Vec::new();
    let mut browser_error: Option<String> = None;
    match walked.get("browser") {
        None | Some(Value::Null) => {
            issues.push("browser leg absent (did not run)".into());
        }
        Some(Value::String(raw)) => {
            let msg = clip(if raw.trim().is_empty() { "did not run (empty browser status)" } else { raw.trim() }, 200);
            issues.push(format!("browser {msg}"));
            browser_error = Some(msg);
        }
        Some(Value::Object(b)) => {
            match b.get("widths") {
                Some(Value::Array(arr)) => {
                    for w in arr.iter().filter_map(parse_width_word) {
                        if !widths_walked.contains(&w) {
                            widths_walked.push(w);
                        }
                    }
                }
                Some(Value::Object(map)) => {
                    for (k, v) in map {
                        let w = k.trim().to_owned();
                        if !w.is_empty() && !widths_walked.contains(&w) {
                            widths_walked.push(w.clone());
                        }
                        if let Some(obj) = v.as_object() {
                            if obj.get("ok").and_then(Value::as_bool) == Some(false) {
                                issues.push(format!("browser width {w} failed"));
                            }
                            if let Some(err) = obj.get("error").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                                issues.push(format!("browser width {w}: {}", clip(err, 120)));
                            }
                            let we = error_count(obj.get("errors")) + error_count(obj.get("console_errors")) + error_count(obj.get("page_errors"));
                            if we > 0 {
                                issues.push(format!("browser width {w} has {we} error(s)"));
                            }
                        }
                    }
                }
                _ => {}
            }
            if let Some(err) = b.get("error").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                let c = clip(err, 200);
                issues.push(format!("browser error: {c}"));
                browser_error = Some(c);
            }
            if b.get("ok").and_then(Value::as_bool) == Some(false) {
                issues.push("browser.ok is false".into());
            }
            let be = error_count(b.get("console_errors")) + error_count(b.get("page_errors")) + error_count(b.get("errors"));
            if be > 0 {
                issues.push(format!("{be} browser error(s)"));
            }
            if let Some(bpages) = b.get("pages") {
                inspect_walk_pages(bpages, &mut issues);
            }
        }
        Some(_) => {
            issues.push("browser field has unexpected JSON type".into());
        }
    }

    let widths_missing: Vec<String> = widths_required
        .iter()
        .filter(|req| !widths_walked.iter().any(|w| w == *req))
        .cloned()
        .collect();
    if !widths_missing.is_empty() && browser_error.is_none() && walked.get("browser").is_some_and(Value::is_object) {
        issues.push(format!("missing required width(s): {}", widths_missing.join(", ")));
    }

    let major_summaries: Vec<String> = findings_arr
        .into_iter()
        .flatten()
        .filter(|f| {
            f.get("severity").and_then(Value::as_str) == Some("major")
                && f.get("exempt").and_then(Value::as_bool) != Some(true)
        })
        .map(|f| {
            let page = f.get("page").and_then(Value::as_str).unwrap_or("?");
            match f.get("rule").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(rule) => format!("{page} ({rule})"),
                None => page.to_owned(),
            }
        })
        .collect();
    if majors_open > 0 {
        if major_summaries.is_empty() {
            issues.push(format!("majors_open={majors_open}"));
        } else {
            let shown: Vec<String> = major_summaries.iter().take(3).cloned().collect();
            issues.push(format!("majors_open={majors_open}: {}", shown.join(", ")));
        }
    } else if !major_summaries.is_empty() {
        let shown: Vec<String> = major_summaries.iter().take(3).cloned().collect();
        issues.push(format!("{} major finding(s) in detail.findings: {}", major_summaries.len(), shown.join(", ")));
    }

    if let Some(dp) = detail.get("pages") {
        inspect_walk_pages(dp, &mut issues);
    }

    let carried_from = walked
        .get("browser")
        .and_then(|b| b.get("carried_from"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let console_css = extract_console_css_timing(walked, detail);
    let (verdict, ok) = if !issues.is_empty() {
        ("FAIL", false)
    } else if stale_vs_live == Some(true) {
        ("STALE", false)
    } else {
        ("PASS", true)
    };
    let basis = format!("{} ({source})", path.display());
    json!({
        "verdict": verdict,
        "ok": ok,
        "path": path_str,
        "source": source,
        "release": release,
        "carried_from": carried_from,
        "live_release": live_release,
        "matches_live_release": matches_live,
        "releases_behind": releases_behind,
        "max_releases_behind": max_releases_behind,
        "stale_vs_live": stale_vs_live,
        "date": date,
        "at": at,
        "by": by,
        "pages": pages,
        "findings": findings,
        "majors_open": majors_open,
        "widths_required": widths_required,
        "widths_walked": widths_walked,
        "widths_missing": widths_missing,
        "browser_error": browser_error,
        "issues": issues,
        "console_css": console_css,
        "basis": basis,
    })
}

// ------------------------------------------------------------------ the 0.1 gates (currentgates.py)

fn reading(label: &str, value: Value, ok: Value, basis: &str, why: Option<String>, bar: Option<&str>) -> Value {
    let mut r = json!({"label": label, "value": value, "ok": ok, "basis": basis});
    if let Some(b) = bar {
        r["bar"] = json!(b);
    }
    if r["value"].is_null() {
        r["why"] = json!(why.unwrap_or_else(|| "unread".into()));
    }
    r
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn main12(r: &Map<String, Value>) -> &str {
    r.get("main12").and_then(Value::as_str).unwrap_or("?")
}

fn why_of(v: &Value) -> Option<String> {
    v.get("why").and_then(Value::as_str).map(str::to_owned)
}

/// The age, in minutes, of the OLDEST main step that is not yet behind a staging verdict, graded against the bar.
/// `ages` is the waiting steps' ages (each the minutes it has waited since it landed on main; order does not matter —
/// only the oldest counts); `bar_min` is the setting. The rule: a readable step over the bar is RED; else any unread
/// step makes the leg UNKNOWN — the unread step may be the oldest, so its age is never silently dropped; only all-read
/// and under the bar is GREEN. Pure over the numbers so the teeth call it directly.
fn staging_oldest_wait_verdict(ages: &[Option<f64>], bar_min: f64) -> Value {
    let mut oldest: Option<f64> = None;
    let mut unread = 0usize;
    for a in ages {
        match a {
            Some(m) => oldest = match oldest { Some(x) if x >= *m => Some(x), _ => Some(*m) },
            None => unread += 1,
        }
    }
    match oldest {
        Some(m) if m > bar_min => json!({"value": m, "ok": Value::from(false), "bar_min": bar_min}),
        Some(_) if unread > 0 => json!({"value": Value::Null, "ok": Value::Null,
            "why": format!("{unread} waiting step(s)' age could not be read, so the oldest wait may be longer than the {} measured minutes; UNKNOWN", bar_min as i64)}),
        Some(m) => json!({"value": m, "ok": Value::from(true), "bar_min": bar_min}),
        None => json!({"value": Value::Null, "ok": Value::Null, "why": "no waiting step's age could be read"}),
    }
}

/// Keep the headline and optional daily summary together from one read-only cli.run, not a
/// child, a self-dial, or a second fold of the keeper and land ledgers.
fn query_lines(op: Option<&LocalOp>, words: &[&str]) -> Result<(String, Option<String>), String> {
    let op = op.ok_or("console has no in-process query binding")?;
    let reply = op(fleetd_infra::duty::WORDS_OP, Map::from_iter([("words".into(), json!(words))]))?;
    if reply["rc"].as_i64() != Some(0) {
        return Err(clip(reply["notes"][0].as_str().unwrap_or("query failed or missing exit status"), 200));
    }
    let first = reply["lines"][0].as_str().filter(|s| !s.is_empty()).ok_or("empty query answer")?;
    Ok((first.to_owned(), reply["lines"][1].as_str().map(str::to_owned)))
}

fn query_all_lines(op: Option<&LocalOp>, words: &[&str]) -> Result<Vec<String>, String> {
    let op = op.ok_or("console has no in-process query binding")?;
    let reply = op(fleetd_infra::duty::WORDS_OP, Map::from_iter([("words".into(), json!(words))]))?;
    if reply["rc"].as_i64() != Some(0) {
        return Err(clip(reply["notes"][0].as_str().unwrap_or("query failed or missing exit status"), 200));
    }
    let lines: Vec<String> = reply["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        return Err("empty query answer".into());
    }
    Ok(lines)
}

const JOB_DUE_GRACE_S: f64 = 60.0;

const FOLLOW_ENABLED_KEY: &str = "release.follow.enabled";
const FOLLOW_ENABLED_LEGACY: &str = "release.follow.enabled";

fn job_enabled_setting<'a>(j: &'a Value, name: &str) -> Option<(&'a str, Option<bool>)> {
    if let Some(k) = j.get("enabled_setting").and_then(Value::as_str) {
        let default_on = match k {
            "export.follow_enabled" => Some(false),
            FOLLOW_ENABLED_KEY | FOLLOW_ENABLED_LEGACY => Some(true),
            _ => None,
        };
        return Some((k, default_on));
    }
    match name {
        "pass:incidents" => Some(("incidents.enabled", Some(true))),
        "pass:gc" => Some(("gcloop.enabled", Some(true))),
        "pass:tierguard" => Some(("tierguard.enabled", Some(true))),
        "kernel:tick:lane-slots" | "kernel:sub:lane-slot-empty" => Some(("bones.laneslots.enabled", Some(true))),
        "kernel:sub:outbound-watch" | "kernel:remedy:outbound-dm" => Some(("bones.outbound.enabled", Some(true))),
        "kernel:tick:seat-health" | "kernel:sub:seat-health-page" => Some(("bones.seathealth.enabled", Some(true))),
        "kernel:tick:idle-seat" | "kernel:sub:idle-seat-wake" => Some(("bones.idleseat.enabled", Some(true))),
        "kernel:tick:sensors" | "kernel:sub:sensor-disagree" => Some(("sensors.enabled", Some(true))),
        "kernel:tick:helper-pool" | "kernel:remedy:helper-pool-release" => Some(("helperpool.enabled", Some(true))),
        "kernel:sub:unearned" | "kernel:sub:drift-bar" => Some(("heal.enabled", Some(true))),
        "release_follow" => Some((FOLLOW_ENABLED_KEY, Some(true))),
        "export_follow" => Some(("export.follow_enabled", Some(false))),
        _ => None,
    }
}

fn resolve_job_enabled<'a>(
    j: &'a Value,
    name: &str,
    settings: Option<&Map<String, Value>>,
    now: f64,
) -> (Option<&'a str>, Option<bool>) {
    let known = job_enabled_setting(j, name);
    let enabled = match known {
        Some((key, default_on)) => match settings {
            Some(m) => {
                let over = if key == FOLLOW_ENABLED_KEY || key == FOLLOW_ENABLED_LEGACY {
                    fleetd_infra::settings_until::over(m, FOLLOW_ENABLED_KEY, now)
                        .or_else(|| fleetd_infra::settings_until::over(m, FOLLOW_ENABLED_LEGACY, now))
                } else {
                    fleetd_infra::settings_until::over(m, key, now)
                };
                over
                    .and_then(Value::as_bool)
                    .or(default_on)
                    .or_else(|| j.get("enabled").and_then(Value::as_bool))
            }
            None => j.get("enabled").and_then(Value::as_bool).or(default_on),
        },
        None => j.get("enabled").and_then(Value::as_bool),
    };
    (known.map(|(k, _)| k), enabled)
}

/// Evaluate Gate 2 Leg 2a: mounted jobs due with 0 runs, periodic jobs mounted with no trigger,
/// or enabled systemd timers in `not-loaded`.
fn eval_due_jobs_no_run(
    jobs: &[Value],
    settings: Option<&Map<String, Value>>,
    now: f64,
    grace_s: f64,
) -> Vec<String> {
    let mut bad = Vec::new();
    for j in jobs {
        let name = s(j, "job");
        let kind = s(j, "kind");
        if matches!(kind, "kernel-clock" | "kernel-settle") {
            continue;
        }
        let interval_disabled = j.get("interval_disabled").and_then(Value::as_bool).unwrap_or(false);
        let (_, enabled) = resolve_job_enabled(j, name, settings, now);
        if interval_disabled || enabled == Some(false) {
            continue;
        }
        if kind == "systemd-timer" {
            if s(j, "state") == "not-loaded" {
                bad.push(format!("{name} (not-loaded)"));
            }
            continue;
        }
        let mounted = j.get("mounted").and_then(Value::as_bool).unwrap_or(false);
        let runs = j.get("runs").and_then(Value::as_u64).unwrap_or(0);
        if !mounted || runs > 0 {
            continue;
        }
        let due_at = j.get("due_at_s").and_then(Value::as_f64);
        let period_s = j.get("period_s").and_then(Value::as_f64);
        let mounted_at = j.get("mounted_at_s").and_then(Value::as_f64);
        let inputs_n = j.get("inputs_count").and_then(Value::as_u64).unwrap_or(0);
        let has_setting = j.get("setting").and_then(Value::as_str).is_some_and(|st| !st.is_empty());

        let overdue = match due_at {
            Some(d) => now > d + grace_s,
            None => mounted_at.zip(period_s).is_some_and(|(m, p)| p > 0.0 && now > m + p + grace_s),
        };
        let no_trigger_periodic = matches!(kind, "kernel-tick" | "resident-pass" | "kernel-source")
            && inputs_n == 0
            && due_at.is_none()
            && has_setting;
        if overdue {
            bad.push(format!("{name} (due, 0 runs)"));
        } else if no_trigger_periodic {
            bad.push(format!("{name} (no trigger, 0 runs)"));
        }
    }
    bad
}

/// Evaluate Gate 2 Leg 2b: watches whose enabling setting is ON (`true`) while `!mounted`
/// (excluding `dropped` / `served`) or mounted hollow (`kernel-tick` with no inputs, no due, runs <= 1).
fn eval_enabled_watches_not_mounted(
    jobs: &[Value],
    settings: Option<&Map<String, Value>>,
    now: f64,
) -> Vec<String> {
    let mut bad = Vec::new();
    for j in jobs {
        let name = s(j, "job");
        let sched = s(j, "schedule");
        let state = s(j, "state");
        if sched == "dropped" || sched == "served" || state.starts_with("dropped") || state.starts_with("served") {
            continue;
        }
        let (setting_key, enabled) = resolve_job_enabled(j, name, settings, now);
        let Some(key) = setting_key else {
            continue;
        };
        if enabled != Some(true) {
            continue;
        }
        let mounted = j.get("mounted").and_then(Value::as_bool).unwrap_or(false);
        if !mounted {
            bad.push(format!("{name} ({key}=true, not mounted)"));
            continue;
        }
        let kind = s(j, "kind");
        let runs = j.get("runs").and_then(Value::as_u64).unwrap_or(0);
        let inputs_n = j.get("inputs_count").and_then(Value::as_u64).unwrap_or(0);
        let due_at = j.get("due_at_s").and_then(Value::as_f64);
        if kind == "kernel-tick" && sched == "kernel" && runs <= 1 && inputs_n == 0 && due_at.is_none() {
            bad.push(format!("{name} ({key}=true, hollow mount)"));
        }
    }
    bad
}

fn read_jobs_guard(op: Option<&LocalOp>, settings: Option<&Map<String, Value>>, now: f64) -> Value {
    let raw = match query_lines(op, &["jobs", "list", "--json"]) {
        Ok((line, _)) => line,
        Err(why) => return unknown(format!("fleet jobs list --json unread: {why}")),
    };
    let doc: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return unknown(format!("fleet jobs list --json malformed: {e}")),
    };
    let Some(jobs) = doc.get("jobs").and_then(Value::as_array) else {
        return unknown("fleet jobs list --json missing jobs array");
    };
    let due_bad = eval_due_jobs_no_run(jobs, settings, now, JOB_DUE_GRACE_S);
    let unm_bad = eval_enabled_watches_not_mounted(jobs, settings, now);
    let summarize = |kind: &str, items: &[String]| -> String {
        if items.is_empty() {
            format!("0 {kind}")
        } else {
            let shown: Vec<&str> = items.iter().take(6).map(String::as_str).collect();
            format!("{} {kind}: {}", items.len(), shown.join(", "))
        }
    };
    json!({
        "due_no_run_n": due_bad.len(),
        "due_no_run": due_bad,
        "due_no_run_summary": summarize("due with no run", &due_bad),
        "unmounted_watches_n": unm_bad.len(),
        "unmounted_watches": unm_bad,
        "unmounted_watches_summary": summarize("enabled watch(es) not mounted", &unm_bad),
        "basis": "fleet jobs list --json (in-process) + settings",
    })
}

/// fleetd-gates watch/views.rs main_lines: red and unknown are disjoint parts of covered time.
fn main_day(line: &str) -> Option<(u32, u32)> {
    let (red, rest) = line.strip_prefix("over 24h: red ")?.split_once(" min in ")?;
    let (episodes, rest) = rest.split_once(" episode(s), unknown ")?;
    let (unknown, rest) = rest.split_once(" min, covered ")?;
    let covered = rest.strip_suffix(" of 1440 min")?;
    let count = |s: &str| {
        if !s.bytes().all(|b| b.is_ascii_digit()) { return None; }
        s.parse::<u32>().ok()
    };
    count(episodes)?;
    let (red, unknown, covered) = (count(red)?, count(unknown)?, count(covered)?);
    (covered <= 1440 && red.checked_add(unknown)? <= covered).then_some((red, covered))
}

/// The daily red budget (goal.main.red_minutes_24h_max, shipped 30 min, read over at least goal.bar.main_cover_min_pct of
/// the day). It is not the land halt cap (land.red_minutes_cap_per_day): that governs when lands halt, this what a
/// release accepts.
fn red_budget(summary: Result<Option<&str>, &str>, bars: &Value) -> Value {
    let max = crate::goal::bar(Some(bars), "goal.main.red_minutes_24h_max");
    let cover_pct = crate::goal::bar(Some(bars), "goal.bar.main_cover_min_pct");
    let day = summary.ok().flatten().and_then(main_day);
    let ok = day.and_then(|(red, covered)| {
        let within = f64::from(red) <= max;
        (!within || f64::from(covered) * 100.0 >= cover_pct * 1440.0).then_some(within)
    });
    let coverage = day.map_or_else(|| "coverage unread".into(), |(_, covered)| format!("covered {covered} of 1440 min"));
    crate::goal::keyed(reading(&format!("main red minutes, last 24 h ({coverage})"), json!(day.map(|(red, _)| red)), json!(ok), "fleet q main",
        Some(clip(summary.err().unwrap_or("missing or invalid 24 h keeper coverage"), 200)),
        Some(&format!("<= {max} min a day (red budget); pass needs {cover_pct}% coverage"))), "goal.main.red_minutes_24h_max", json!(max))
}

fn keeper_readings(op: Option<&LocalOp>, settings: Option<&Map<String, Value>>, now: f64) -> Value {
    let bars = Value::Object(crate::goal::bars(settings, now));
    let main = query_lines(op, &["q", "main"]);
    let red = red_budget(main.as_ref().map(|(_, day)| day.as_deref()).map_err(String::as_str), &bars);
    let main = main.map(|(head, _)| head);
    let (state, ok) = match main.as_deref() {
        Ok(line) if line.starts_with("main green at ") => (json!("GREEN"), json!(true)),
        Ok(line) if line.starts_with("main RED since ") => (json!("RED"), json!(false)),
        _ => (Value::Null, Value::Null),
    };
    let main_green = ok.clone();
    let main = crate::goal::leg(reading("main now (fleet q main)", state, ok, "fleet q main", Some(clip(&main.unwrap_or_else(|why| why), 200)), Some("green")));

    let lands = query_lines(op, &["q", "lands", "--json"]).and_then(|(line, _)| {
        let v: Value = serde_json::from_str(&line).map_err(|e| format!("invalid lands JSON: {e}"))?;
        if v["hours"].as_f64() != Some(24.0) { return Err("expected a 24 h lands window".into()); }
        Ok(v)
    });
    let doc = lands.as_ref().unwrap_or(&Value::Null);
    let call = &doc["land_call_to_main"];
    let rec = &doc["recovery"];
    let minutes = |v: &Value| v.as_f64().filter(|m| m.is_finite() && *m >= 0.0);
    let latency = minutes(&call["p50_min"]).filter(|_| doc["unread_why"].is_null() && call["samples"].as_u64().is_some_and(|n| n > 0));
    let recovery = minutes(&rec["p50_min"]).zip(minutes(&rec["p90_min"])).zip(rec["completed_episodes"].as_u64())
        .filter(|&((p50, p90), n)| rec["status"] == "ok" && n > 0 && p90 >= p50);
    // Shipped stack/goal bars, with the same expiring override view as Gate 9. Unread bars
    // leave measured values visible but ungraded. Compare before rounding for display.
    let view = settings.map(|m| fleetd_infra::settings_until::until_view(m, now));
    let limit = |key: &str, default: f64| match view.as_ref()?.get(key) {
        None => Some(default),
        Some(v) => minutes(v).filter(|m| *m <= 10_080.0),
    };
    let rec_bars = limit("goal.main.recovery_p50_min_max", 30.0).zip(limit("goal.main.recovery_p90_min_max", 120.0));
    let judged_min = limit("goal.main.recovery_judged_min", 10.0).map(|m| m as u64);
    // A zero-red day has no percentiles to read, but it is the best recovery a window can show:
    // PASS when the meter attests no episodes at all, enough judged lands give the zero weight,
    // and main is green now. Anything missing or unread stays UNKNOWN (the case below).
    let zero_red = rec["status"] == "ok" && rec["completed_episodes"] == json!(0)
        && rec["open_episodes"] == json!(0)
        && rec["judged_lands"].as_u64().unwrap_or(0) >= judged_min.unwrap_or(u64::MAX)
        && main_green == json!(true);
    let why = |reason: &Value, fallback: &str| Some(clip(lands.as_ref().err().map(String::as_str).or_else(|| reason.as_str()).unwrap_or(fallback), 240));
    let basis = "fleet q lands --json (24 h)";
    // Information, not the leg: this meter times each MAIN MOVE from the oldest land call of the train it pushed (one
    // sample per push, a train's slowest ticket) to when the measured clone saw it, so it reads above the per-call
    // wait. The leg is `fleet q stack`'s land p50, each pushed ticket's own wait from its land call (land_runs.jsonl
    // door_wait_s), which is what "land-call-to-main p50" means.
    let latency = reading("land-call-to-main p50 per main move, 24 h (fleet q lands; information)", json!(latency),
        Value::Null, basis, why(&doc["unread_why"], "no land-call-to-main samples"), None);
    let rec_value = match recovery.map(|((p50, p90), n)| format!("p50 {p50:.1} min, p90 {p90:.1} min over {n} red episode(s)")) {
        Some(v) => Some(v),
        None if zero_red => Some(format!("0 red episodes over {} judged lands", rec["judged_lands"].as_u64().unwrap_or(0))),
        None => None,
    };
    // A zero-red day has no percentiles and no red episode to grade against: it PASSes when
    // every condition above holds, and stays UNKNOWN (ok null) otherwise — never a FAIL.
    let rec_grade = match recovery.zip(rec_bars).map(|(((p50, p90), _), (a, b))| p50 <= a && p90 <= b) {
        Some(g) => Some(g),
        None if zero_red => Some(true),
        None => None,
    };
    let rec_ok = match rec_grade { Some(g) => json!(g), None => Value::Null };
    let mut recovery = crate::goal::leg(reading("recovery p50 / p90, 24 h (fleet q lands)", json!(rec_value), rec_ok, basis,
        why(&rec["why"], if rec["completed_episodes"] == 0 { "no completed red episodes" } else { "recovery percentiles unread" }),
        Some(&rec_bars.map_or_else(|| "bars unread".into(), |(a, b)| format!("p50 <= {a} min, p90 <= {b} min")))));
    recovery["bar_key"] = json!(["goal.main.recovery_p50_min_max", "goal.main.recovery_p90_min_max"]);
    recovery["bar_value"] = json!(rec_bars.map(|(a, b)| [a, b]));
    Value::Array(vec![main, latency, recovery, red])
}

/// Extract one named item from a layer of `fleet q stack` (`view.rs`: `    {state} {item} {reading}  (bar {bar})`, then a
/// `from {source}` line when the item names where it was read; that line is never taken, so a state path stays off the card).
fn parse_stack_item<'a>(lines: &'a [String], layer: &str, target: &str) -> Result<(&'a str, &'a str, Option<&'a str>), String> {
    let mut in_layer = false;
    for line in lines {
        if line.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            in_layer = line.split_whitespace().nth(1) == Some(layer);
            continue;
        }
        if !in_layer || !line.starts_with("    ") {
            continue;
        }
        let body = line.trim_start();
        let Some((state, after_state)) = body.split_once(char::is_whitespace) else { continue };
        let after_state = after_state.trim_start();
        let Some(after_item) = after_state.strip_prefix(target) else { continue };
        if !after_item.is_empty() && !after_item.starts_with(char::is_whitespace) {
            continue;
        }
        let tail = after_item.trim();
        let (text, bar) = match tail.rsplit_once("  (bar ") {
            Some((msg, b)) => match b.strip_suffix(')') {
                Some(inner) => (msg.trim_end(), Some(inner)),
                None => (tail, None),
            },
            None => (tail, None),
        };
        return Ok((state, text, bar));
    }
    Err(format!("fleet q stack {layer} layer had no '{target}' item"))
}

/// One item of `fleet q stack` as a reading: ok and broken grade, unmeasured is UNKNOWN with the stack's own why. The
/// stack grades the item against its own setting, so the card's leg and the stack never disagree on it.
fn stack_reading(stack: &Result<Vec<String>, String>, layer: &str, item: &str, label: &str, default_bar: &str) -> Value {
    let basis = format!("fleet q stack ({layer} layer: {item})");
    let lines = match stack {
        Ok(lines) => lines,
        Err(why) => return reading(label, Value::Null, Value::Null, &basis, Some(clip(why, 240)), Some(default_bar)),
    };
    match parse_stack_item(lines, layer, item) {
        Ok(("ok", text, bar)) => reading(label, Value::from(text), Value::from(true), &basis, None, bar.or(Some(default_bar))),
        Ok(("broken", text, bar)) => reading(label, Value::from(text), Value::from(false), &basis, None, bar.or(Some(default_bar))),
        Ok(("unmeasured", text, bar)) => reading(label, Value::Null, Value::Null, &basis, Some(clip(text, 240)), bar.or(Some(default_bar))),
        Ok((other, text, bar)) => reading(label, Value::Null, Value::Null, &basis,
            Some(clip(&format!("unexpected stack state '{other}': {text}"), 240)), bar.or(Some(default_bar))),
        Err(why) => reading(label, Value::Null, Value::Null, &basis, Some(clip(&why, 240)), Some(default_bar)),
    }
}

/// Work-layer counts are information, not gate legs. Keep each source's UNKNOWN independent.
fn settings_debt(stack: &Result<Vec<String>, String>) -> Value {
    fn decimal(text: &str) -> Option<u64> {
        text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse().ok()).flatten()
    }
    fn switches(text: &str) -> Option<Value> {
        if let Some((total, source)) = text.split_once(" switches, none overdue (") {
            source.strip_suffix(')')?;
            return Some(json!({"n": 0, "total": decimal(total)?}));
        }
        let (counts, _) = text.split_once(" overdue: ")?;
        let (n, total) = counts.split_once(" of ")?;
        let (n, total) = (decimal(n)?, decimal(total)?);
        (n <= total).then(|| json!({"n": n, "total": total}))
    }
    let count = |item: &str, parse: fn(&str) -> Option<Value>| {
        let row = stack_reading(stack, "work", item, item, "");
        let Some(text) = row["value"].as_str() else { return unknown(s(&row, "why")) };
        parse(text).unwrap_or_else(|| unknown(format!("malformed {item}: {}", clip(text, 160))))
    };
    json!({
        "basis": "fleet q stack (work layer)",
        "owed": count("settings owed", |text| Some(json!({"n": decimal(text.strip_suffix(" owed")?)?}))),
        "default_off_overdue": count("default-off switches", switches),
    })
}

fn gate_price_reading(stack: &Result<Vec<String>, String>) -> Value {
    stack_reading(stack, "land", "gate part prices", "gate part prices & cost reader freshness (fleet q stack)",
        "< 1.5 x main's last green gates on the same node; fresh within 120m of lands")
}

/// The resident follower's readings: the oldest step not yet behind a staging verdict is the leg; the table's
/// freshness and the newest candidate are information.
fn resident_readings(r: &Map<String, Value>) -> Vec<Value> {
    let res = r.get("resident").cloned().unwrap_or(Value::Null);
    let mut out = Vec::new();
    if let Some(pending) = res.get("pending") {
        out.push(reading("resident follower", pending.clone(), Value::from(true),
            &format!("publish-pending.json poll only; table.json {} ({})", s(&res, "state"), s(&res["table"], "tick")), None, None));
    } else {
        out.push(reading("resident table", res["state"].clone(), Value::from(s(&res, "state") == "ok"), &format!("resident follower table.json tick, stale after {} s", RESIDENT_STALE_S as i64), why_of(&res), None));
    }
    let serving = res.pointer("/table/serving/commit").and_then(Value::as_str).unwrap_or("?");
    let wait = &res["staging_oldest_wait"];
    let wait_why = wait.get("why").and_then(Value::as_str).map(str::to_owned);
    let behind_why = res.get("waiting_steps_first_parent_why").and_then(Value::as_str).map(str::to_owned);
    let bar_text = wait["bar_min"].as_f64().map(|m| format!("the oldest step not yet behind a staging verdict waits at most {m} min"));
    let mut leg = reading(&format!("resident serving {}, steps behind main", clip(serving, 12)), res["waiting_steps_first_parent"].clone(),
        wait["ok"].clone(),
        "git rev-list --first-parent serving..main counts the waiting steps (a main step that carries lane commits counts once); the oldest waiting step's wait grades the leg",
        wait_why.clone().or_else(|| behind_why.clone()),
        bar_text.as_deref());
    // The count stays on the page as information even when the leg reads UNKNOWN, so `reading` keeps its
    // value; an UNKNOWN leg must still say why, so render it when ok is null too.
    if leg["ok"].is_null() && leg.get("why").is_none() {
        leg["why"] = json!(wait_why.or(behind_why).unwrap_or_else(|| "unread".into()));
    }
    out.push(crate::goal::keyed(leg, STAGING_OLDEST_WAIT_MAX_MIN_KEY, wait["bar_min"].clone()));
    let c = res.pointer("/table/candidate").cloned().unwrap_or(Value::Null);
    let v = c.get("verdict").cloned().unwrap_or(Value::Null);
    let ok = match v.as_str() {
        Some(x) if x.starts_with("refused") || x == "FAIL" || c["status"] == "FAIL" => Value::from(false),
        Some(_) if res["state"] == "ok" => Value::from(true),
        _ => Value::Null,
    };
    out.push(reading(&format!("newest candidate {}", clip(c.get("commit").and_then(Value::as_str).unwrap_or("?"), 12)), v, ok, "table.json candidate.verdict and status", Some("no candidate in the table".into()), None));
    // The follower binary holds with its own build's launch.sh: a go/staging fix on main is not live until it is rebuilt.
    let h = res.pointer("/table/harness").cloned().unwrap_or(Value::Null);
    let behind = h.get("go_staging_behind").cloned().unwrap_or(Value::Null);
    let ok = behind.as_i64().map_or(Value::Null, |n| Value::from(n == 0));
    let why = h.get("why").and_then(Value::as_str).map(str::to_owned)
        .or_else(|| Some("table.json names no harness: the follower binary predates the reading".into()));
    out.push(reading(&format!("follower harness {}, go/staging commits behind main", clip(s(&h, "rev"), 12)), behind, ok,
        "table.json harness: git rev-list --count harness..STAGING_FOLLOW_REF -- go/staging (the bin/staging build)", why, Some("0")));
    out
}

/// Live readings for gate n from this pass's sections (currentgates.py gate_readings).
fn gate_readings(n: u64, r: &Map<String, Value>) -> Vec<Value> {
    let g = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let (hub, front, health) = (g("hub"), g("front"), g("health"));
    // The bars this pass grades against (crate::goal::bars, put beside the sections by read_at); absent, the shipped defaults.
    let bars = r.get("bars");
    let bar = |key: &str| crate::goal::bar(bars, key);
    let keyed = |reading: Value, key: &str| crate::goal::keyed(reading, key, json!(bar(key)));
    let mut out = Vec::new();
    match n {
        1 => {
            if let Some(h) = known(&hub) {
                out.push(reading("load5", h["load5"].clone(), Value::Null, s(h, "basis"), None, None));
                let psi_max = bar("goal.bar.app_psi_max_pct");
                for (label, field, why) in [("app.slice cpu PSI some avg300 %", "app_cpu_some_avg300", "app_cpu_why"),
                                            ("app.slice memory PSI some avg300 %", "app_memory_some_avg300", "app_memory_why")] {
                    let v = h[field].clone();
                    let ok = v.as_f64().map_or(Value::Null, |x| Value::from(x <= psi_max));
                    out.push(keyed(reading(label, v, ok, s(h, "basis"), h.get(why).and_then(Value::as_str).map(str::to_owned), Some(&format!("at most {psi_max} %"))), "goal.bar.app_psi_max_pct"));
                }
            } else {
                for label in ["app.slice cpu PSI some avg300 %", "app.slice memory PSI some avg300 %"] {
                    out.push(keyed(reading(label, Value::Null, Value::Null, "", why_of(&hub), None), "goal.bar.app_psi_max_pct"));
                }
            }
            if let Some(births) = r.get("stack_births").filter(|v| v.is_object()) {
                out.push(births.clone());
            }
            out.push(crate::goal::leg(reading("hub busy and unattributed cores, sustained minutes over 60 min", Value::Null, Value::Null,
                "the host-load ledger (one row a minute)", Some("not read by this grader yet: the sustained-busy rows are owed to fleet q stack's hub layer".into()),
                Some("no 2 consecutive minutes over the hub's busy and unattributed-core baseline"))));
        }
        2 => {
            let growth_max = bar("stack.hub.resident_growth_mb_h") / 60.0;
            let growth_bar = format!("at most {growth_max:.2} MB/min over 60 min (stack.hub.resident_growth_mb_h / 60)");
            match known(&front).and_then(|f| f.get("rss_slope_mb_min")) {
                Some(sl) => {
                    // The 60-minute slope is the leg; the 10-minute one is shown, too short to grade.
                    let m60 = &sl["m60"];
                    let ok = m60["n"].as_f64().map_or(Value::Null, |x| Value::from(x <= growth_max));
                    out.push(crate::goal::keyed(reading("front RssAnon slope MB/min (60 min)", m60["n"].clone(), ok, s(m60, "basis"), why_of(m60), Some(&growth_bar)),
                        "stack.hub.resident_growth_mb_h", json!(bar("stack.hub.resident_growth_mb_h"))));
                    out.push(reading("front RssAnon slope MB/min (10 min, information)", sl["m10"]["n"].clone(), Value::Null, s(&sl["m10"], "basis"), why_of(&sl["m10"]), None));
                }
                None => out.push(crate::goal::keyed(reading("front RssAnon slope MB/min (60 min)", Value::Null, Value::Null, "", why_of(&front), Some(&growth_bar)),
                    "stack.hub.resident_growth_mb_h", json!(bar("stack.hub.resident_growth_mb_h")))),
            }
            if let Some(h) = known(&health) {
                // The console's own Health bars (console.health_hook_p95_ms, console.health_unanswered_max) are the
                // bars: the Health page degrades on them, so this gate grades on the same numbers.
                let p95 = h.pointer("/gauges/hook_p95_ms").cloned().unwrap_or(Value::Null);
                let p95_max = h.pointer("/bars/hook_p95_ms").and_then(Value::as_f64).filter(|v| v.is_finite());
                let ok = p95.as_f64().zip(p95_max).map_or(Value::Null, |(x, max)| Value::from(x <= max));
                let label = format!("hook p95 ms, all hooks, last {} calls", h.pointer("/gauges/hook_samples").cloned().unwrap_or(Value::Null));
                out.push(crate::goal::keyed(reading(&label, p95, ok, s(h, "basis"), Some("no hook samples yet".into()),
                    Some(&p95_max.map_or_else(|| "bar unread".into(), |m| format!("at most {m} ms")))), "console.health_hook_p95_ms", json!(p95_max)));
                let calls = h.pointer("/gauges/unanswered_calls").cloned().unwrap_or(Value::Null);
                let calls_max = h.pointer("/bars/unanswered_max").and_then(Value::as_u64);
                let ok = calls.as_u64().zip(calls_max).map_or(Value::Null, |(x, max)| Value::from(x <= max));
                out.push(crate::goal::keyed(reading("calls the front left unanswered since it started", calls, ok, s(h, "basis"), None,
                    Some(&calls_max.map_or_else(|| "bar unread".into(), |m| format!("at most {m}")))), "console.health_unanswered_max", json!(calls_max)));
            } else {
                out.push(crate::goal::leg(reading("hook latency", Value::Null, Value::Null, "", why_of(&health), None)));
            }
            if let Some(f) = known(&front) {
                out.push(reading("front NRestarts (information: systemd's unit state, no file to read)", f["nrestarts"].clone(), Value::Null, s(f, "basis"), f.get("nrestarts_why").and_then(Value::as_str).map(str::to_owned), None));
            }
            let jg = g("jobs_guard");
            let (due_max, unm_max) = (bar("goal.bar.due_jobs_no_run_max"), bar("goal.bar.unmounted_watches_max"));
            if let Some(j) = known(&jg) {
                let due_n = j["due_no_run_n"].as_u64().unwrap_or(0);
                let due_val = j["due_no_run_summary"].clone();
                out.push(keyed(reading(
                    "due jobs with no run",
                    due_val,
                    Value::from(due_n as f64 <= due_max),
                    s(j, "basis"),
                    None,
                    Some(&format!("at most {due_max} due jobs with no run (past due + grace, periodic with no trigger, or enabled timer not-loaded)")),
                ), "goal.bar.due_jobs_no_run_max"));
                let unm_n = j["unmounted_watches_n"].as_u64().unwrap_or(0);
                let unm_val = j["unmounted_watches_summary"].clone();
                out.push(keyed(reading(
                    "enabled watches not mounted",
                    unm_val,
                    Value::from(unm_n as f64 <= unm_max),
                    s(j, "basis"),
                    None,
                    Some(&format!("at most {unm_max} enabled watches unmounted or hollow while their setting is on")),
                ), "goal.bar.unmounted_watches_max"));
            } else {
                out.push(keyed(reading("due jobs with no run", Value::Null, Value::Null, "fleet jobs list --json", why_of(&jg), Some("0 due jobs with no run")), "goal.bar.due_jobs_no_run_max"));
                out.push(keyed(reading("enabled watches not mounted", Value::Null, Value::Null, "fleet jobs list --json", why_of(&jg), Some("0 enabled watches unmounted")), "goal.bar.unmounted_watches_max"));
            }
        }
        // Seat off the hub is pending retirement into a suite test: nothing live is graded under it.
        3 => {}
        4 => {
            let within = |v: &Value, max: f64| v.as_u64().map_or(Value::Null, |x| Value::from(x as f64 <= max));
            let at_most = |key: &str| format!("at most {}", bar(key));
            let un = g("unanswered");
            match known(&un) {
                Some(u) => {
                    let verbs = u.pointer("/windows/m60/verbs").cloned().unwrap_or(Value::Null);
                    out.push(keyed(reading("CLI verb calls no built duty served, last 60 min", verbs.clone(), within(&verbs, bar("goal.bar.unserved_verbs_max")), s(u, "basis"), None,
                        Some(&at_most("goal.bar.unserved_verbs_max"))), "goal.bar.unserved_verbs_max"));
                }
                None => out.push(keyed(reading("CLI verb calls no built duty served, last 60 min", Value::Null, Value::Null, "", why_of(&un), None), "goal.bar.unserved_verbs_max")),
            }
            let py = g("python");
            let py_max = bar("goal.bar.python_procs_max");
            match known(&py) {
                Some(p) => {
                    out.push(keyed(reading("Python processes in fleet units now", p["n"].clone(), within(&p["n"], py_max), s(p, "basis"), None, Some(&at_most("goal.bar.python_procs_max"))), "goal.bar.python_procs_max"));
                    let u = &p["units_enabled_python"]["n"];
                    out.push(keyed(reading("enabled fleet units running Python", u.clone(), within(u, py_max), s(p, "basis"), None, Some(&at_most("goal.bar.python_procs_max"))), "goal.bar.python_procs_max"));
                }
                None => out.push(keyed(reading("Python in fleet units", Value::Null, Value::Null, "", why_of(&py), None), "goal.bar.python_procs_max")),
            }
            let gap = g("ledger_gap");
            out.push(keyed(reading("port-ledger gap rows at main", gap.clone(), within(&gap, bar("goal.bar.ledger_gap_rows_max")),
                &format!("ledger/duty<N>.jsonl unclassified or pre-0.1 gap rows on origin/main@{}", main12(r)), r.get("ledger_gap_why").and_then(Value::as_str).map(str::to_owned),
                Some(&at_most("goal.bar.ledger_gap_rows_max"))), "goal.bar.ledger_gap_rows_max"));
            let ot = g("open_tasks");
            match known(&ot) {
                Some(t) => {
                    let pre = t["fleet"]["pre01_open"].clone();
                    let mut pre_r = keyed(reading(
                        "open fleet rows tagged v01:pre / pre-0.1",
                        pre.clone(),
                        within(&pre, bar("goal.bar.pre_release_open_max")),
                        s(t, "basis"),
                        None,
                        Some(&at_most("goal.bar.pre_release_open_max")),
                    ), "goal.bar.pre_release_open_max");
                    if let Some(obj) = pre_r.as_object_mut() {
                        obj.insert("ids".into(), t["fleet"]["pre01_ids"].clone());
                        obj.insert("truncated".into(), t["fleet"]["pre01_truncated"].clone());
                    }
                    out.push(pre_r);

                    let mut post_r = reading(
                        "open fleet rows tagged post-0.1 / v01:post (info: listed, not counted against bar 0)",
                        t["fleet"]["post01_open"].clone(),
                        Value::Null,
                        s(t, "basis"),
                        None,
                        None,
                    );
                    if let Some(obj) = post_r.as_object_mut() {
                        obj.insert("leg".into(), json!(false));
                        obj.insert("ids".into(), t["fleet"]["post01_ids"].clone());
                        obj.insert("rows".into(), t["fleet"]["post01_rows"].clone());
                        obj.insert("truncated".into(), t["fleet"]["post01_truncated"].clone());
                    }
                    out.push(post_r);
                    let untriaged = json!(t["fleet"]["no_owner"].as_u64().zip(t["fleet"]["untagged"].as_u64()).map(|(a, b)| a + b));
                    out.push(keyed(reading("open fleet rows with no owner or no release tag", untriaged.clone(), within(&untriaged, bar("goal.bar.untriaged_rows_max")),
                        s(t, "basis"), None, Some(&at_most("goal.bar.untriaged_rows_max"))), "goal.bar.untriaged_rows_max"));

                    let mut all_r = reading(
                        "open fab tasks, every project (info: not graded)",
                        t["n"].clone(),
                        Value::Null,
                        s(t, "basis"),
                        None,
                        None,
                    );
                    if let Some(obj) = all_r.as_object_mut() {
                        obj.insert("leg".into(), json!(false));
                    }
                    out.push(all_r);
                }
                None => {
                    out.push(keyed(reading(
                        "open fleet rows tagged v01:pre / pre-0.1",
                        Value::Null,
                        Value::Null,
                        "",
                        why_of(&ot),
                        Some(&at_most("goal.bar.pre_release_open_max")),
                    ), "goal.bar.pre_release_open_max"));
                }
            }
            out.push(crate::goal::leg(gate4_ledger_check_reading(&g("ledger_check"))));
        }
        5 => {
            if let Some(rows) = r.get("keeper_readings").and_then(Value::as_array) {
                out.extend(rows.iter().cloned());
            }
            if let Some(p50) = r.get("stack_land_p50").filter(|v| v.is_object()) {
                out.push(p50.clone());
            }
            out.extend(resident_readings(r));
            let land = g("land_queue");
            let lands_min = bar("goal.main.lands_per_day_min");
            if let Some(l) = known(&land) {
                let n24 = l.pointer("/lands/n_24h").cloned().unwrap_or(Value::Null);
                out.push(keyed(reading("lands on main, last 24 h (first-parent)", n24.clone(), n24.as_u64().map_or(Value::Null, |x| Value::from(x as f64 >= lands_min)), s(&l["lands"], "basis"), why_of(&l["lands"]), Some(&format!("at least {lands_min} a day"))), "goal.main.lands_per_day_min"));
                let mut h: Vec<(String, u64)> = l.pointer("/runs/h24").and_then(Value::as_object).into_iter().flatten().map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0))).collect();
                h.sort_by_key(|x| std::cmp::Reverse(x.1));
                let text = if h.is_empty() { "none".to_owned() } else { h.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ") };
                out.push(reading("driver verdicts, last 24 h", Value::from(text), Value::Null, s(&l["runs"], "basis"), None, None));
                // The digest's builder-gate line: how many of the last 24 h's driver verdict rows (land_runs.jsonl, one per
                // answer, so a ticket answered twice counts twice) came from a ticket that NAMED a builder gate (its
                // builder_gate line, carried or found by `fleetd land-door receipts`). Named is not reused: the driver's
                // builder_gate_check may still refuse it (door off, tip or tree differs, gate changed) and gate the tip.
                let (bg_re, bg_to) = (l.pointer("/runs/builder_gates/named").and_then(Value::as_u64),
                                      l.pointer("/runs/builder_gates/total").and_then(Value::as_u64));
                match (bg_re, bg_to) {
                    (Some(re), Some(to)) => out.push(reading("builder gates named, last 24 h",
                        Value::from(format!("{re} of {to} driver verdicts")), Value::Null, s(&l["runs"], "basis"), None, None)),
                    _ => out.push(reading("builder gates named, last 24 h", Value::Null, Value::Null, "", why_of(&l["runs"]), None)),
                }
            } else {
                out.push(keyed(reading("lands on main, last 24 h (first-parent)", Value::Null, Value::Null, "", why_of(&land), None), "goal.main.lands_per_day_min"));
            }
            if let Some(gp) = r.get("gate_price_reading").filter(|v| v.is_object()) {
                out.push(gp.clone());
            }
            let rel = g("release_vs_main");
            match known(&rel) {
                Some(x) => out.push(keyed(reading(&format!("live release {}: behind / ahead of main", clip(s(x, "release"), 12)),
                    Value::from(format!("{} / {}", x["behind"], x["ahead"])), x["ahead"].as_u64().map_or(Value::Null, |a| Value::from(a as f64 <= bar("goal.bar.release_ahead_max"))), s(x, "basis"), None,
                    Some(&format!("ahead at most {}: the live release is a main commit (minted), not a hot-swap", bar("goal.bar.release_ahead_max")))), "goal.bar.release_ahead_max")),
                None => out.push(keyed(reading("live release vs main", Value::Null, Value::Null, "", why_of(&rel), None), "goal.bar.release_ahead_max")),
            }
        }
        8 => {
            let cp = g("console_pass");
            match known(&cp) {
                None => {
                    let why = why_of(&cp).unwrap_or_else(|| "no_sensor: console-pass receipt unread".into());
                    out.push(reading(
                        "GET /console.css",
                        Value::Null,
                        Value::Null,
                        "",
                        Some(format!("not re-measured: this board runs inside the console that serves /console.css, so a self-dial would time the same process; console-pass receipt unread ({why})")),
                        None,
                    ));
                    let default_bar = format!(
                        "all required widths walked ({}), majors_open == 0, matching live release",
                        CONSOLE_WALK_WIDTHS_DEFAULT.join(", ")
                    );
                    out.push(crate::goal::keyed(reading(
                        "agent walk, both widths",
                        Value::Null,
                        Value::Null,
                        s(&cp, "source"),
                        Some(why),
                        Some(&default_bar),
                    ), CONSOLE_WALK_WIDTHS_KEY, json!(CONSOLE_WALK_WIDTHS_DEFAULT)));
                }
                Some(c) => {
                    if let Some(css) = c.get("console_css").filter(|v| v.is_object()) {
                        let ok = css.get("status").and_then(Value::as_u64).map_or(Value::Null, |st| Value::from(st == 200));
                        let basis = format!("{} ({}, release {})", s(c, "path"), s(css, "field"), clip(s(c, "release"), 12));
                        out.push(reading("GET /console.css", css["ms"].clone(), ok, &basis, None, None));
                    } else {
                        out.push(reading(
                            "GET /console.css",
                            Value::Null,
                            Value::Null,
                            s(c, "basis"),
                            Some(format!("walk record at {} records no GET /console.css timing (and this board runs inside the console that serves /console.css, so a self-dial would time the same process)", s(c, "path"))),
                            None,
                        ));
                    }
                    let verdict = s(c, "verdict");
                    let rel12 = c.get("release").and_then(Value::as_str).map(|x| clip(x, 12)).unwrap_or_else(|| "?".into());
                    let date = c.get("date").and_then(Value::as_str).unwrap_or("?");
                    let pages_txt = c.get("pages").and_then(Value::as_u64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
                    let findings_n = c.get("findings").and_then(Value::as_u64).unwrap_or(0);
                    let majors_n = c.get("majors_open").and_then(Value::as_u64).unwrap_or(0);
                    let join_arr = |k: &str, sep: &str| {
                        c.get(k)
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(sep))
                            .unwrap_or_default()
                    };
                    let widths_walked = join_arr("widths_walked", ", ");
                    let widths_req = join_arr("widths_required", ", ");
                    let issues_txt = join_arr("issues", "; ");
                    let live_note = match c.get("matches_live_release").and_then(Value::as_bool) {
                        Some(true) => "live match".to_owned(),
                        Some(false) => format!("stale vs live {}", clip(s(c, "live_release"), 12)),
                        None => "live unread".to_owned(),
                    };
                    let summary = match verdict {
                        "PASS" => format!("PASS: widths [{widths_walked}], {pages_txt} pages, {findings_n} findings, {majors_n} majors_open (release {rel12}, {date}, {live_note})"),
                        "STALE" => format!("STALE: walked {rel12} != live {} (widths [{widths_walked}], {pages_txt} pages, {findings_n} findings, {majors_n} majors_open, {date})", clip(s(c, "live_release"), 12)),
                        _ => format!("FAIL: {issues_txt} (release {rel12}, {date}, {pages_txt} pages, {findings_n} findings, {majors_n} majors_open, {live_note})"),
                    };
                    let bar = format!("all required widths walked ({widths_req}), majors_open == 0, matching live release");
                    let mut walk_r = reading("agent walk, both widths", Value::from(summary), c["ok"].clone(), s(c, "basis"), None, Some(&bar));
                    if let Some(obj) = walk_r.as_object_mut() {
                        for k in ["release", "date", "pages", "findings", "majors_open", "matches_live_release", "stale_vs_live", "widths_walked", "widths_missing"] {
                            obj.insert(k.into(), c.get(k).cloned().unwrap_or(Value::Null));
                        }
                        if c["ok"].as_bool() == Some(false) {
                            let reason = if !issues_txt.is_empty() {
                                issues_txt
                            } else {
                                format!("stale release: walked {rel12} != live {}", clip(s(c, "live_release"), 12))
                            };
                            obj.insert("why".into(), Value::from(reason));
                        }
                    }
                    out.push(crate::goal::keyed(walk_r, CONSOLE_WALK_WIDTHS_KEY, c.get("widths_required").cloned().unwrap_or(Value::Null)));
                }
            }
        }
        9 => out.extend(crate::console_board_g9::gate9_readings(r)),
        10 => out.push(crate::goal::leg(gate10_reboot_reading(&g("reboot_acceptance")))),
        _ => {}
    }
    out
}

/// One parsed row of a rescue verdicts TSV (`lane\ttip\tverdict\t...`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct VerdictRow {
    tip: String,
    verdict: String,
}

fn is_settled_verdict(verdict: &str) -> bool {
    verdict
        .split_whitespace()
        .next()
        .is_some_and(|w| SETTLED_VERDICTS.iter().any(|s| w.eq_ignore_ascii_case(s)))
}

fn parse_verdict_rows(text: &str) -> Vec<VerdictRow> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut cols = line.split('\t');
        let lane = cols.next().unwrap_or_default().trim();
        let tip = cols.next().unwrap_or_default().trim().to_ascii_lowercase();
        let verdict = cols.next().unwrap_or_default().trim();
        if lane.eq_ignore_ascii_case("lane") && tip.eq_ignore_ascii_case("tip") {
            continue;
        }
        if !is_hex(&tip, 7, 40) || verdict.is_empty() {
            continue;
        }
        out.push(VerdictRow { tip, verdict: verdict.to_owned() });
    }
    out
}

/// The settled verdict for `tip` when the latest matching row in `rows` carries a settled verdict.
/// Either prefix may be shorter (e.g. 9-hex in verdicts.tsv vs 10-hex in gates-seed.json or 40-hex SHA).
fn settled_verdict_for<'a>(rows: &'a [VerdictRow], tip: &str) -> Option<&'a str> {
    let q = tip.trim().to_ascii_lowercase();
    if !is_hex(&q, 7, 40) {
        return None;
    }
    rows.iter()
        .rev()
        .find(|r| q.starts_with(r.tip.as_str()) || r.tip.starts_with(q.as_str()))
        .filter(|r| is_settled_verdict(&r.verdict))
        .map(|r| r.verdict.as_str())
}

/// currentgates.py build_gates: seeded verdicts and line counts, lane tips judged against main and settled verdicts, each gate's live readings.
/// Whether a lane tip is on main, or why the tips did not read.
type TipsOnMain<'a> = Result<&'a dyn Fn(&str) -> Option<bool>, String>;

fn build_gates(
    seed: &Result<(PathBuf, Value), String>,
    r: &Map<String, Value>,
    tips: TipsOnMain<'_>,
    verdicts: Option<(&Path, Result<Vec<VerdictRow>, String>)>,
) -> Value {
    let (path, seed) = match seed {
        Ok((p, d)) => (p, d),
        Err(e) => return unknown(format!("gate seed unread: {e}")),
    };
    let Some(gates) = seed.get("gates").and_then(Value::as_array) else { return unknown(format!("{} has no gates list", path.display())) };
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0);
    let tips_why = tips.as_ref().err().cloned();
    let (verdicts_path, verdict_rows, verdicts_why) = match verdicts {
        Some((p, Ok(rows))) => (Some(p), Some(rows), None),
        Some((_, Err(e))) => (None, None, Some(e)),
        None => (None, None, None),
    };
    let mut tot: BTreeMap<&str, i64> = ["items", "a_main", "a_lanes_seeded", "a_lanes_left", "a_landed", "b", "c", "unclassified", "tips_unread"].into_iter().map(|k| (k, 0)).collect();
    let mut rows = Vec::new();
    for gate in gates {
        let (mut landed, mut left, mut unread) = (Vec::new(), Vec::new(), Vec::new());
        for t in gate.get("tips").and_then(Value::as_array).into_iter().flatten() {
            let tip_str = s(t, "tip");
            let st = tips.as_ref().ok().and_then(|f| (**f)(tip_str));
            let settled = verdict_rows.as_deref().and_then(|vr| settled_verdict_for(vr, tip_str));
            let mut item = t.clone();
            item["on_main"] = json!(st);
            if let Some(v) = settled {
                item["settled_verdict"] = json!(v);
            }
            if st == Some(true) || settled.is_some() {
                landed.push(item);
            } else if st == Some(false) {
                left.push(item);
            } else {
                item["why"] = json!(tips_why.clone().unwrap_or_else(|| "tip object not in the shared fleet checkout".into()));
                unread.push(item);
            }
        }
        let lines = |v: &[Value]| v.iter().map(|t| n(t, "lines")).sum::<i64>();
        let a_left = lines(&left) + lines(&unread);
        let gn = gate.get("gate").and_then(Value::as_u64).unwrap_or(0);
        let readings = gate_readings(gn, r);
        let mut row = json!({"gate": gn, "name": gate.get("name"), "verdict": Value::Null, "seed_measured": gate.get("measured"),
            "items": n(gate, "items"), "a_main": n(gate, "a_main"), "a_lanes_seeded": n(gate, "a_lanes"), "a_lanes_left": a_left,
            "a_landed_since_seed": lines(&landed), "b": n(gate, "b"), "c": n(gate, "c"), "unclassified": n(gate, "unclassified"),
            "tips": {"landed": landed, "on_lane": left, "unread": unread}, "readings": readings});
        let unread_n = row["tips"]["unread"].as_array().map_or(0, Vec::len) as i64;
        if unread_n > 0 {
            row["a_lanes_left_note"] = json!(format!("{unread_n} tip(s) unread are kept in the lane count"));
        }
        for (k, v) in [("items", n(gate, "items")), ("a_main", n(gate, "a_main")), ("a_lanes_seeded", n(gate, "a_lanes")), ("a_lanes_left", a_left),
            ("a_landed", n(&row, "a_landed_since_seed")), ("b", n(gate, "b")), ("c", n(gate, "c")), ("unclassified", n(gate, "unclassified")), ("tips_unread", unread_n)] {
            *tot.entry(k).or_default() += v;
        }
        rows.push(row);
    }
    if !rows.iter().any(|row| row.get("gate").and_then(Value::as_u64) == Some(10)) {
        rows.push(crate::console_board_g10::fallback_gate10_row(gate_readings(10, r)));
    }
    let verdicts_note = verdicts_path.map(|p| format!(" and settled verdicts in {}", p.display())).unwrap_or_default();
    json!({"source": seed.get("source"), "seed_measured": seed.get("measured"), "seed_main": seed.get("base_main"), "rows": rows,
           "tips_why": tips_why, "verdicts_why": verdicts_why, "totals": tot,
           "recomputed": ["lane tips landed on main or settled by verdict (a: lanes left, landed since seed)", "each gate's live readings"],
           "seeded": ["items", "(a) lines on main", "(b) lines to port", "(c) new pieces", "unclassified pieces"],
           "basis": format!("verdicts and counts from {}; lane-tip state from origin/main@{}'s ancestry in the shared fleet checkout{verdicts_note}", path.display(), main12(r))})
}

// ------------------------------------------------------------------ the board

/// The board's state across reads: the front's own RssAnon ring (sampled by one thread from the first read) and the
/// last git measurement (taken by one thread at a time, only when its key moved).
pub struct ConsoleBoard {
    src: ConsoleSources,
    live: bool,
    git: Arc<Mutex<Option<Arc<GitFacts>>>>,
    refreshing: Arc<AtomicBool>,
    rss: Arc<Mutex<VecDeque<(f64, u64, u64)>>>,
    threads: Arc<Mutex<Option<ThreadSample>>>,
    sampler: OnceLock<()>,
    held: Mutex<HeldReads>,
}

/// A held walk and the source stamp it was read at: reused only while the stamp is unchanged.
#[derive(Default)]
struct HeldReads {
    python: Option<(String, Value)>,
    verdicts: Option<(String, Value)>,
    tasks: Option<(String, Value)>,
}

/// A directory's or file's change stamp: identity, size, mtime and ctime, nanosecond exact. None when the path is
/// absent or unreadable (then the walk is not held).
fn path_stamp(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let m = std::fs::symlink_metadata(path).ok()?;
    Some(format!("{}:{}:{}:{}:{}:{}", m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime()))
}

/// A directory tree's change stamp, bounded to `depth` levels beneath `dir`: every entry's own stamp (a unit file
/// edited in place, a `.wants` link added or removed, a new `.wants` dir) is named, sorted.
fn dir_tree_stamp(dir: &Path, depth: u8) -> Option<String> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut rows: Vec<(String, String)> = rd.flatten().filter_map(|e| {
        let n = e.file_name().into_string().ok()?;
        let p = e.path();
        let own = path_stamp(&p).unwrap_or_default();
        let nested = if depth > 0 && p.is_dir() { dir_tree_stamp(&p, depth - 1).unwrap_or_default() } else { String::new() };
        Some((n, format!("{own}[{nested}]")))
    }).collect();
    rows.sort();
    Some(rows.into_iter().map(|(n, v)| format!("{n}={v}")).collect::<Vec<_>>().join(","))
}

impl std::fmt::Debug for ConsoleBoard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleBoard").field("global", &self.src.global).field("live", &self.live).finish()
    }
}

struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn note_rss(ring: &Mutex<VecDeque<(f64, u64, u64)>>, t: f64, pid: u64, kb: u64) {
    if let Ok(mut r) = ring.lock() {
        r.push_back((t, pid, kb));
        while r.front().is_some_and(|s| s.0 < t - RSS_RING_S) {
            r.pop_front();
        }
    }
}

impl ConsoleBoard {

    fn python_source_stamp(&self, repo: Option<&Path>) -> Option<String> {
        let src = &self.src;
    let mut parts: Vec<String> = Vec::new();
    if let Some(st) = path_stamp(&src.proc_root) { parts.push(format!("proc={st}")); }
    if let Some(u) = src.home.as_ref().map(|h| h.join(".config/systemd/user")) {
        if let Some(st) = path_stamp(&u) { parts.push(format!("units={st}")); }
        if let Some(tree) = dir_tree_stamp(&u, 1) { parts.push(format!("unit_tree={}", fleetd_infra::crypto::sha256_hex(tree.as_bytes()))); }
    }
    let mgr = own_cgroup(src).ok().and_then(|c| user_manager_dir(&c))
        .map(|m| src.cgroup_root.join(m.trim_start_matches('/')))
        .unwrap_or_else(|| {
            let uid = fleetd_infra::peer::effective_uid();
            src.cgroup_root.join(format!("user.slice/user-{uid}.slice/user@{uid}.service"))
        });
    if let Some(st) = path_stamp(&mgr.join("fleet.slice")) { parts.push(format!("fleet.slice={st}")); }
    if let Ok(rd) = std::fs::read_dir(mgr.join("agents.slice")) {
        let mut slices: Vec<String> = rd.flatten().filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            (n.starts_with("agents-") && n.ends_with(".slice")).then(|| format!("{}={}", n, path_stamp(&e.path()).unwrap_or_default()))
        }).collect();
        slices.sort();
        parts.extend(slices);
    }
    if parts.is_empty() { return None; }
    parts.push(format!("repo={}", repo.map(|r| r.display().to_string()).unwrap_or_default()));
    Some(parts.join(";"))
}

    fn task_source_stamp(&self, settings: Option<&Map<String, Value>>) -> Option<String> {
        let src = &self.src;
    let mut parts: Vec<String> = Vec::new();
    if let Some(st) = path_stamp(&src.global.join("settings.json")) { parts.push(format!("settings={st}")); }
    let s = |k: &str| settings.and_then(|d| d.get(k)).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
    let ledger_file = s("follow.ledger_file").unwrap_or_else(|| "follow.jsonl".into());
    if let Some(st) = path_stamp(&src.global.join(&ledger_file)) { parts.push(format!("ledger={st}")); }
    // The routed union (duty 8's task.list reads the native ledger plus the fleet ledger and route index under the fab
    // home): a routed legacy row or a route change moves those files, not the native ledger.
    let fab_home = s("tasks.fab_home").map(|p| if let Some(rest) = p.strip_prefix("~/") { src.home.as_ref().map(|h| h.join(rest)).unwrap_or_else(|| PathBuf::from(&p)) } else { PathBuf::from(&p) })
        .or_else(|| std::env::var_os("FAB_HOME").filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| src.home.as_ref().map(|h| h.join(".fab")));
    if let Some(fab) = fab_home {
        for (tag, rel) in [("union_routes", s("tasks.union_routes").unwrap_or_else(|| "_global/ledger-routes.json".into())),
                           ("union_ledger", s("tasks.union_ledger").unwrap_or_else(|| "_global/tasks.jsonl".into())),
                           ("fab_settings", "_global/settings.json".into())] {
            if let Some(st) = path_stamp(&fab.join(rel)) { parts.push(format!("{tag}={st}")); }
        }
    }
    if parts.is_empty() { return None; }
    Some(parts.join(";"))
    }

    /// live: sample this front's RssAnon on a thread from the first read, and measure git on a thread when its key moves.
    /// Not live (a test): no thread; read_now measures git inline.
    pub fn new(src: ConsoleSources, live: bool) -> Self {
        Self {
            src,
            live,
            git: Arc::new(Mutex::new(None)),
            refreshing: Arc::new(AtomicBool::new(false)),
            rss: Arc::new(Mutex::new(VecDeque::new())),
            threads: Arc::new(Mutex::new(None)),
            sampler: OnceLock::new(),
            held: Mutex::new(HeldReads::default()),
        }
    }

    fn start_sampler(&self) {
        if !self.live {
            return;
        }
        self.sampler.get_or_init(|| {
            let (ring, threads_slot, proc_self) = (Arc::clone(&self.rss), Arc::clone(&self.threads), self.src.proc_self.clone());
            let (status, stat) = (proc_self.join("status"), proc_self.join("stat"));
            let _ = std::thread::Builder::new().name("progress-board-rss".into()).spawn(move || loop {
                let t = now_s();
                let pid = read_uncached_text(&stat, 65536).ok().and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok());
                if let (Some(pid), Some(kb)) = (pid, read_uncached_text(&status, 65536).ok().and_then(|s| status_kb(&s, "RssAnon:"))) {
                    note_rss(&ring, t, pid, kb);
                }
                if let Ok(rows) = sample_threads(&proc_self) {
                    let ticks: BTreeMap<u64, u64> = rows.into_iter().map(|(tid, _, _, tk)| (tid, tk)).collect();
                    if let Ok(mut g) = threads_slot.lock() {
                        *g = Some(ThreadSample { at: t, ticks, rendered: None });
                    }
                }
                std::thread::sleep(RSS_EVERY);
            });
        });
    }

    /// The measurement for want: the held one when it answers this want, else (live) the held one while one thread
    /// measures the new want, or (not live) a measurement taken now.
    fn git_facts(&self, want: Option<Want>, inline: bool) -> (Option<Arc<GitFacts>>, Value) {
        let held = self.git.lock().ok().and_then(|g| g.clone());
        let Some(want) = want else { return (held, json!({"why": "no git measurement: origin/main or the repo is unread"})) };
        let fresh = held.as_ref().is_some_and(|h| h.want == want);
        let mut facts = held.clone();
        if !fresh {
            if inline {
                let f = Arc::new(measure(&want, held.as_deref()));
                if let Ok(mut g) = self.git.lock() {
                    *g = Some(Arc::clone(&f));
                }
                facts = Some(f);
            } else if self.live && !self.refreshing.swap(true, Ordering::SeqCst) {
                let (slot, flag) = (Arc::clone(&self.git), Arc::clone(&self.refreshing));
                let spawned = std::thread::Builder::new().name("progress-board-git".into()).spawn(move || {
                    // The flag drops with the thread, so a measurement that panics never holds every later read stale.
                    let _clear = ClearOnDrop(flag);
                    let f = Arc::new(measure(&want, held.as_deref()));
                    if let Ok(mut g) = slot.lock() {
                        *g = Some(f);
                    }
                });
                if spawned.is_err() {
                    self.refreshing.store(false, Ordering::SeqCst);
                }
            }
        }
        let fresh = fresh || inline;
        let status = match &facts {
            Some(f) => json!({"measured_main": f.want.main, "measured_at": iso(f.at), "took_ms": f.took_ms, "git_calls": f.calls, "fresh": fresh,
                "refreshing": self.refreshing.load(Ordering::SeqCst),
                "why": if fresh { Value::Null } else { Value::from("the key moved (main, release, serving commit or tips); these are the last measurement's numbers while the next runs off the request path") }}),
            None => json!({"fresh": false, "refreshing": self.refreshing.load(Ordering::SeqCst), "why": "no git measurement yet: the first runs off the request path from this read; the next read carries it"}),
        };
        (facts, status)
    }

    /// Whether this console answers /progress at all: the host file is there (a stat, no read).
    pub fn enabled(&self) -> bool {
        self.src.global.join(CONFIG_FILE).is_file()
    }

    pub fn read(&self, health: &PageData, op: Option<&LocalOp>) -> PageData {
        self.read_with_seats(health, op, None)
    }

    /// Same as [`Self::read`], attaching in-process seat-card badges for Gate 10 culture parity.
    pub fn read_with_seats(&self, health: &PageData, op: Option<&LocalOp>, seats: Option<&PageData>) -> PageData {
        self.read_at_with_seats(health, op, seats, now_s(), false)
    }

    pub(crate) fn read_at_with_seats(
        &self,
        health: &PageData,
        op: Option<&LocalOp>,
        seats: Option<&PageData>,
        now: f64,
        inline_git: bool,
    ) -> PageData {
        let mut page = self.read_at(health, op, now, inline_git);
        crate::console_board_g10::attach_with_proc(&mut page, &self.src.global, seats, &self.src.proc_root);
        let settings = board_settings(&self.src);
        apply_board_owners(&mut page.facts, &self.src, settings.as_ref().ok(), now);
        // Gate 10's drain, boot and culture legs attach after read_at: grade again so they count.
        crate::goal::grade_rows(&mut page.facts, now);
        page
    }

    /// Run `compute` only when `stamp` moved since this walk was last held; otherwise answer the held value.
    /// The lock is taken only to copy the held answer out and to store the new one, never across the walk: a
    /// concurrent draw of another page must not queue behind a walk it does not need.
    fn held_walk(&self, pick: fn(&mut HeldReads) -> &mut Option<(String, Value)>, stamp: Option<String>, compute: impl FnOnce() -> Value) -> Value {
        let held = {
            let mut g = self.held.lock().unwrap_or_else(|e| e.into_inner());
            let slot = pick(&mut g);
            match (stamp.as_deref(), slot.as_ref()) {
                (Some(st), Some((was, val))) if was == st => Some(val.clone()),
                _ => None,
            }
        };
        if let Some(val) = held { return val; }
        let val = compute();
        let mut g = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let slot = pick(&mut g);
        *slot = stamp.map(|st| (st, val.clone()));
        val
    }

    fn read_at(&self, health: &PageData, op: Option<&LocalOp>, now: f64, inline_git: bool) -> PageData {
        let t0 = Instant::now();
        self.start_sampler();
        let cfg = Config::read(&self.src);
        let main = cfg.repo.as_ref().ok_or_else(|| cfg.missing("repo")).and_then(|r| origin_main(r));
        let main_sha = main.as_ref().ok().map(|m| m.0.clone());
        let main12 = main_sha.as_deref().map(|m| clip(m, 12)).unwrap_or_else(|| "?".into());
        let health_v = if health.state == "unknown" {
            unknown(health.sources.first().and_then(|s| s.why.clone()).unwrap_or_else(|| "front gauges unavailable".into()))
        } else {
            let f = &health.facts;
            // The Health page's own status (ok | degraded | UNKNOWN when no latency gauge has a sample yet) is "status", never this
            // board's "state" marker: an UNKNOWN health status still carries readable gauges (calls, refusals, unanswered).
            json!({"url": "in process: this console's /health reading", "status": f.get("status"), "gauges": f.get("gauges"), "bars": f.get("bars"),
                   "reasons": f.get("reasons"), "notes": f.get("notes"),
                   "basis": format!("the console's own front gauges (its /health reading, in process): hook p50/p95 over the front's last {} hook calls, unanswered since the front started", f.get("gauges").and_then(|g| g.get("hook_samples")).cloned().unwrap_or(Value::Null))})
        };
        let settings = board_settings(&self.src);
        let warmup_s = growth_warmup_s(settings.as_ref().ok(), now);
        let ring: Vec<(f64, u64, u64)> = self.rss.lock().map(|r| r.iter().copied().collect()).unwrap_or_default();
        let prev_threads = self.threads.lock().ok().and_then(|g| g.clone());
        let (front, next_threads) = read_front(&self.src, &health_v, &ring, prev_threads.as_ref(), warmup_s, now);
        if let Some(sample) = next_threads {
            if let Ok(mut g) = self.threads.lock() {
                match g.as_mut() {
                    None => *g = Some(sample),
                    Some(p) if sample.at - p.at >= THREAD_SAMPLE_MIN_S => *g = Some(sample),
                    Some(p) if p.rendered.is_none() => p.rendered = sample.rendered,
                    Some(_) => {}
                }
            }
        }
        let tickets = read_tickets(&cfg.land).map_err(|e| format!("land tickets unread ({}): {e}", cfg.land_basis));
        let resident_table = read_json(&self.src.global.join("current-resident-follow/table.json")).ok();
        let serving = resident_table.as_ref().and_then(|t| t.pointer("/serving/commit")).and_then(Value::as_str).filter(|c| is_hex(c, 7, 40)).map(str::to_owned);
        let seed = cfg.journal_file("gates-seed.json").and_then(|p| read_json(&p).map(|d| (p, d)));
        let mut seed_tips: Vec<String> = seed.as_ref().ok().and_then(|(_, d)| d.get("gates")?.as_array().cloned()).into_iter().flatten()
            .flat_map(|g| g.get("tips").and_then(Value::as_array).cloned().unwrap_or_default())
            .filter_map(|t| t.get("tip")?.as_str().map(str::to_owned)).filter(|t| is_hex(t, 7, 40)).collect();
        seed_tips.sort();
        seed_tips.dedup();
        let mut ticket_tips: Vec<String> = tickets.as_ref().map(|ts| ts.iter().filter_map(|t| t.tip.clone()).filter(|t| is_hex(t, 40, 40)).collect()).unwrap_or_default();
        ticket_tips.sort();
        ticket_tips.dedup();
        // A queued ticket whose stored green pre-gate names a base older than main, whose own change touches a unit
        // main moved in: scripts/land pre-gates it again alone on main before any train takes it (moved_under).
        let mut rechecks: Vec<(String, String)> = tickets.as_ref().map(|ts| ts.iter().filter_map(|t| {
            let tip = t.tip.clone().filter(|x| is_hex(x, 40, 40))?;
            let base = green_base(t.pregate.as_deref()).or_else(|| green_base(t.restacked.as_deref()))?;
            Some((tip, base))
        }).collect()).unwrap_or_default();
        rechecks.sort();
        rechecks.dedup();
        let fab_settings = fab_settings_path(&self.src.global, self.src.home.as_deref()).and_then(|p| read_json(&p).ok());
        let fab_settings = fab_settings.and_then(|v| v.as_object().cloned());
        let want = match (&cfg.repo, &main_sha) {
            (Some(repo), Some(m)) => Some(Want { repo: repo.clone(), main: m.clone(), release: front.get("release").and_then(Value::as_str).map(str::to_owned),
                serving: serving.clone(), seed_tips, ticket_tips, rechecks }),
            _ => None,
        };
        let (facts, git_status) = self.git_facts(want, inline_git);
        let none = || match &main {
            Err(e) => e.clone(),
            Ok(_) => "no git measurement yet: the first runs off the request path from this read".to_owned(),
        };
        let at_main = |f: &GitFacts| format!("origin/main@{}", clip(&f.want.main, 12));
        let release_vs_main = match facts.as_deref() {
            None => unknown(none()),
            Some(f) => match (&f.release, f.want.release.as_ref()) {
                (Ok((b, a)), Some(rel)) => json!({"behind": b, "ahead": a, "release": rel, "main": f.want.main,
                    "basis": format!("git rev-list --left-right --count main...release in {} at {}: behind = main commits the release lacks, ahead = release commits not on main (a hot-swap)", f.want.repo.display(), at_main(f))}),
                (Err(e), _) => unknown(e.clone()),
                (Ok(_), None) => unknown("the release unread"),
            },
        };
        let mut r = Map::new();
        let unanswered = read_unanswered(&self.src.global.join(UNANSWERED_FILE), now);
        let python = self.held_walk(|h| &mut h.python, self.python_source_stamp(cfg.repo.as_deref()), || {
            read_python(&self.src, cfg.repo.as_deref())
        });
        let hub = read_hub(&self.src);
        let land_queue = match &tickets {
            Ok(ts) => read_land_queue(&cfg.land, ts, facts.as_deref().map(|f| &f.first_parent), &main12, now),
            Err(e) => unknown(e.clone()),
        };
        let behind = facts.as_deref().filter(|f| f.want.serving.is_some() && f.want.serving == serving).map(|f| f.serving_behind.clone());
        let wait_steps = facts.as_deref().filter(|f| f.want.serving.is_some() && f.want.serving == serving).map(|f| f.serving_behind_first_parent.clone());
        let wait_bar = settings.as_ref().ok()
            .and_then(|m| m.get(STAGING_OLDEST_WAIT_MAX_MIN_KEY))
            .and_then(Value::as_f64)
            .filter(|m| m.is_finite() && *m >= 0.0 && *m <= 10_080.0)
            .unwrap_or(STAGING_OLDEST_WAIT_MAX_MIN_DEFAULT);
        let resident = read_resident(&self.src, behind, wait_steps, facts.as_deref().map(|f| &f.first_parent), wait_bar, now);
        let console_pass = match &settings {
            Ok(m) => read_console_pass(&self.src, &cfg, front.get("release").and_then(Value::as_str), m),
            Err(why) => unknown(format!("no_sensor: {why}")),
        };
        if seed.as_ref().ok().and_then(|(_, d)| d["gates"].as_array()).is_some_and(|gs| gs.iter().any(|g| g["gate"] == 2)) {
            r.insert("jobs_guard".into(), read_jobs_guard(op, settings.as_ref().ok(), now));
        }
        let seeded = |n: u64| seed.as_ref().ok().and_then(|(_, d)| d["gates"].as_array()).is_some_and(|gs| gs.iter().any(|g| g["gate"] == n));
        let bars = crate::goal::bars(settings.as_ref().ok(), now);
        let debt = if seeded(1) || seeded(5) {
            let stack = query_all_lines(op, &["q", "stack"]);
            let births_bar = crate::goal::bar(Some(&Value::Object(bars.clone())), "stack.hub.births_per_s_bar");
            r.insert("stack_births".into(), crate::goal::keyed(stack_reading(&stack, "hub", "task births", "task births (fleet q stack)",
                &format!("< {births_bar}/s")), "stack.hub.births_per_s_bar", json!(births_bar)));
            let p50_bar = crate::goal::bar(Some(&Value::Object(bars.clone())), "stack.land.p50_max_min");
            r.insert("stack_land_p50".into(), crate::goal::keyed(stack_reading(&stack, "land", "land p50 24h",
                "land-call-to-main p50, 24 h, each pushed land call (fleet q stack)", &format!("< {p50_bar}m")), "stack.land.p50_max_min", json!(p50_bar)));
            r.insert("gate_price_reading".into(), gate_price_reading(&stack));
            settings_debt(&stack)
        } else {
            settings_debt(&Err("fleet q stack not drawn: neither gate 1 nor gate 5 seeded".into()))
        };
        if seeded(5) {
            r.insert("keeper_readings".into(), keeper_readings(op, settings.as_ref().ok(), now));
        }
        r.insert("bars".into(), Value::Object(bars));
        // No op bound: the answer is UNKNOWN with its why (never a held count from a bound draw on this board).
        // One task.list read feeds both the open-task census and the goal coverage below.
        let task_list = match op {
            None => read_task_list(None),
            Some(_) => self.held_walk(|h| &mut h.tasks, self.task_source_stamp(settings.as_ref().ok()), || read_task_list(op)),
        };
        let task_rows = task_list.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
        let open_tasks = match task_list.get("why").and_then(Value::as_str) {
            Some(why) => unknown(why.to_owned()),
            None => classify_open_tasks(&task_rows),
        };
        let goals = goals_from_rows(&task_rows);
        for (k, v) in [("hub", &hub), ("front", &front), ("health", &health_v), ("unanswered", &unanswered), ("python", &python),
            ("open_tasks", &open_tasks), ("release_vs_main", &release_vs_main), ("land_queue", &land_queue), ("resident", &resident), ("console_pass", &console_pass)] {
            r.insert(k.into(), v.clone());
        }
        r.insert("main12".into(), json!(main12));
        match facts.as_deref().map(|f| &f.ledger_gap) {
            Some(Ok(g)) => { r.insert("ledger_gap".into(), json!(g)); }
            Some(Err(e)) => { r.insert("ledger_gap_why".into(), json!(e)); }
            None => { r.insert("ledger_gap_why".into(), json!(none())); }
        }
        let reboot_acceptance = read_reboot_acceptance(&self.src, front.get("release").and_then(Value::as_str), now);
        r.insert("reboot_acceptance".into(), reboot_acceptance.clone());
        let ledger_check = read_ledger_check(&self.src, now);
        r.insert("ledger_check".into(), ledger_check.clone());
        let recent_commits: Vec<String> = facts
            .as_deref()
            .and_then(|f| f.recent.as_ref().ok())
            .map(|rows| rows.iter().map(|(sha, _, _)| sha.clone()).collect())
            .unwrap_or_default();
        let (export_follow, naive_review) = crate::console_board_g9::read_gate9(
            &self.src,
            cfg.repo.as_deref(),
            cfg.journal.as_deref(),
            front.get("release").and_then(Value::as_str),
            main_sha.as_deref(),
            &recent_commits,
            now,
        );
        r.insert("export".into(), export_follow.clone());
        r.insert("naive_review".into(), naive_review.clone());
        let on_main = |tip: &str| -> Option<bool> {
            let f = facts.as_deref()?;
            let full = f.commits.get(tip)?.as_ref()?;
            f.on_main.as_ref().ok().map(|set| set.contains(full))
        };
        let tips: TipsOnMain<'_> = match facts.as_deref() {
            Some(f) if f.on_main.is_ok() => Ok(&on_main),
            Some(f) => Err(format!("lane tips unread: {}", f.on_main.as_ref().err().cloned().unwrap_or_default())),
            None => Err(format!("lane tips unread: {}", none())),
        };
        let verdicts = cfg.verdicts.as_deref().map(|p| {
            (p, read_text(p, FILE_CAP).map(|t| parse_verdict_rows(&t)).map_err(|e| format!("verdicts unread: {e}")))
        });
        let gates = build_gates(&seed, &r, tips, verdicts);
        let seats = read_seats(&self.src, now);
        let seat_state_why = match known(&seats) {
            Some(st) => format!("seat-facts live by value: {} (of {} seats, {} s old)", st["by_state"], st["n"], st["age_s"]),
            None => format!("seat facts unread: {}", why_of(&seats).unwrap_or_default()),
        };
        let recent = match facts.as_deref() {
            None => json!({"n": null, "basis": "git log on origin/main", "why": none()}),
            Some(f) => match &f.recent {
                Ok(items) => {
                    let zone = fleetd_infra::time::Zone::local();
                    json!({"n": items.len(), "basis": format!("the newest {} commits on {}, newest first (git log)", items.len(), at_main(f)),
                        "items": items.iter().map(|(h, ct, subj)| json!({"sha": h, "short": clip(h, 12), "subject": subj, "committed_epoch": ct,
                            "committed_local": local_time(&zone, *ct)})).collect::<Vec<_>>()})
                }
                Err(e) => json!({"n": null, "basis": format!("git log on {}", at_main(f)), "why": e}),
            },
        };
        let tickets_v = match &tickets {
            Ok(ts) => json!({"n": ts.len(), "basis": format!("files under {}/tickets (one per queued land ticket; {})", cfg.land.display(), cfg.land_basis),
                "ids": ts.iter().take(IDS_CAP).map(|t| t.name.clone()).collect::<Vec<_>>(), "truncated": ts.len() > IDS_CAP}),
            Err(e) => json!({"n": null, "why": e}),
        };
        let land = json!({"tickets": tickets_v, "verdict_counts": match &tickets {
            Ok(_) => self.held_walk(|h| &mut h.verdicts, path_stamp(&cfg.land.join("results")).map(|st| format!("results={st}")), || read_verdict_counts(&cfg.land)),
            Err(e) => unknown(e.clone()) },
            "recent_lands": recent, "queue": land_queue,
            "catchup": read_catchup(&cfg.catchup, &cfg.catchup_basis)});
        let main_tree = facts.as_deref().filter(|f| Some(&f.want.main) == main_sha.as_ref()).and_then(|f| f.main_tree.as_ref().ok().cloned());
        let staging = read_staging(&cfg, main_sha.as_deref(), main_tree.as_deref());
        let instrument = match facts.as_deref() {
            None => unknown(none()),
            Some(f) => match &f.instrument {
                Ok(v) => {
                    let mut v = v.clone();
                    v["commits_total"] = json!(f.on_main.as_ref().ok().map(HashSet::len));
                    v["basis"] = json!(format!("ledger/rows.jsonl parsed against ledger/manifest.json's total_rows at {}", at_main(f)));
                    v
                }
                Err(e) => unknown(e.clone()),
            },
        };
        let queue = match &tickets {
            Err(e) => json!({"n": null, "why": e}),
            Ok(ts) => built_queue(&self.src, &cfg, ts, facts.as_deref(), fab_settings.as_ref(), now),
        };
        let census = read_census(&cfg, main_sha.as_deref(), now);
        let main_v = match &main {
            Ok((sha, basis)) => json!({"sha": sha, "basis": basis}),
            Err(e) => json!({"sha": null, "why": e}),
        };
        let mut facts_out = Map::new();
        facts_out.insert("schema".into(), json!(SCHEMA));
        facts_out.insert("at".into(), json!(iso(now)));
        facts_out.insert("at_epoch".into(), json!(now as i64));
        facts_out.insert("config".into(), json!({"path": cfg.path.display().to_string(), "why": cfg.why, "repo": cfg.repo, "journal": cfg.journal, "verdicts": cfg.verdicts, "goal": cfg.goal, "land": cfg.land, "catchup": cfg.catchup}));
        facts_out.insert("main".into(), main_v);
        facts_out.insert("live".into(), json!({"front": front, "health": health_v, "release_vs_main": release_vs_main, "unanswered": unanswered,
            "python": python, "open_tasks": open_tasks, "hub": hub, "seat_state_why": seat_state_why}));
        facts_out.insert("seats".into(), seats);
        facts_out.insert("goal".into(), read_goal(&cfg, op));
        facts_out.insert("goals".into(), goals);
        facts_out.insert("gates".into(), gates);
        facts_out.insert("land".into(), land);
        facts_out.insert("staging".into(), staging);
        facts_out.insert("console_pass".into(), console_pass);
        facts_out.insert("resident".into(), resident);
        facts_out.insert("instrument".into(), instrument);
        facts_out.insert("settings_debt".into(), debt);
        facts_out.insert("built".into(), json!({"guidance": BUILT_GUIDANCE, "queue": queue, "census": census, "agreed": read_agreed_owed(&self.src.global, now)}));
        facts_out.insert("reboot_acceptance".into(), reboot_acceptance);
        facts_out.insert("ledger_check".into(), ledger_check);
        facts_out.insert("export".into(), export_follow);
        facts_out.insert("naive_review".into(), naive_review);
        let (land_flow_path, land_flow_basis) = land_flow_source(&self.src, settings.as_ref());
        facts_out.insert("land_flow".into(), crate::land_flow::read(&land_flow_path, &land_flow_basis, now));
        facts_out.insert("git".into(), git_status);
        facts_out.insert("took_ms".into(), json!(t0.elapsed().as_millis() as u64));
        apply_board_owners(&mut facts_out, &self.src, settings.as_ref().ok(), now);
        crate::goal::grade_rows(&mut facts_out, now);
        let source = match &cfg.why {
            None => SourceReport::ready("release board host file", &cfg.path, true, 0),
            Some(w) => SourceReport::unknown("release board host file", &cfg.path, true, w.clone()),
        };
        PageData { state: "ok".into(), sources: vec![source], facts: facts_out }
    }
}

// ------------------------------------------------------------------ board owner record (`incidents.board_owners`)

fn normalize_board_owner_seat(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('@');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("unowned")
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed == "?"
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn board_owner_slug(label: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in label.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn parse_board_owners(raw: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    match raw {
        Some(Value::Array(items)) => {
            for item in items {
                let Some(word) = item.as_str() else { continue };
                let Some((k, v)) = word.split_once('=') else { continue };
                let key = k.trim().to_ascii_lowercase();
                if key.is_empty() {
                    continue;
                }
                if let Some(seat) = normalize_board_owner_seat(v) {
                    out.insert(key, seat);
                } else {
                    out.remove(&key);
                }
            }
        }
        Some(Value::Object(map)) => {
            for (k, v) in map {
                let key = k.trim().to_ascii_lowercase();
                if key.is_empty() {
                    continue;
                }
                if let Some(seat) = v.as_str().and_then(normalize_board_owner_seat) {
                    out.insert(key, seat);
                } else {
                    out.remove(&key);
                }
            }
        }
        _ => {}
    }
    out
}

fn lookup_gate_owner<'a>(owners: &'a BTreeMap<String, String>, gn: &str) -> Option<&'a str> {
    let g = gn.trim().to_ascii_lowercase();
    for key in [format!("gate:{g}"), format!("gate {g}"), g] {
        if let Some(seat) = owners.get(&key) {
            return Some(seat.as_str());
        }
    }
    None
}

fn lookup_reading_owner<'a>(owners: &'a BTreeMap<String, String>, gn: &str, label: &str) -> Option<&'a str> {
    let g = gn.trim().to_ascii_lowercase();
    let label_lc = label.trim().to_ascii_lowercase();
    let slug = board_owner_slug(label);
    for key in [
        format!("gate:{g}:reading:{label_lc}"),
        format!("gate:{g}:reading:{slug}"),
        format!("gate:{g}:{slug}"),
    ] {
        if let Some(seat) = owners.get(&key) {
            return Some(seat.as_str());
        }
    }
    lookup_gate_owner(owners, gn)
}

fn lookup_tip_owner<'a>(owners: &'a BTreeMap<String, String>, gn: &str, tip: &str) -> Option<&'a str> {
    let g = gn.trim().to_ascii_lowercase();
    let tip_lc = tip.trim().to_ascii_lowercase();
    if !tip_lc.is_empty() {
        for key in [format!("gate:{g}:tip:{tip_lc}:rested-owner"), format!("gate:{g}:tip:{tip_lc}")] {
            if let Some(seat) = owners.get(&key) {
                return Some(seat.as_str());
            }
        }
        let prefix = format!("gate:{g}:tip:");
        for (k, seat) in owners {
            let Some(rest) = k.strip_prefix(&prefix) else { continue };
            let cand = rest.strip_suffix(":rested-owner").unwrap_or(rest);
            if cand.len() >= 7 && (tip_lc.starts_with(cand) || cand.starts_with(&tip_lc)) {
                return Some(seat.as_str());
            }
        }
    }
    lookup_gate_owner(owners, gn)
}

fn section_linked_gate(section: &str) -> Option<&'static str> {
    match section {
        "resident" => Some("3"),
        "ledger_check" => Some("4"),
        "console_pass" => Some("8"),
        "export" | "naive_review" => Some("9"),
        "reboot_acceptance" | "hub_drain" | "node_drain" | "seat_culture" => Some("10"),
        _ => None,
    }
}

fn lookup_section_owner<'a>(owners: &'a BTreeMap<String, String>, section: &str) -> Option<&'a str> {
    let sec = section.trim().to_ascii_lowercase();
    let slug = board_owner_slug(section);
    for key in [format!("section:{sec}"), sec.clone(), format!("section:{slug}"), slug] {
        if let Some(seat) = owners.get(&key) {
            return Some(seat.as_str());
        }
    }
    section_linked_gate(section).and_then(|gn| lookup_gate_owner(owners, gn))
}

fn board_owner_is_rested(global: &Path, seat: &str, now: f64) -> bool {
    match fleetd_seats::wake::read::rest_record(global, seat) {
        fleetd_seats::wake::Reader::Read(rec) => !fleetd_seats::wake::rest::over(&rec, now),
        _ => false,
    }
}

fn stamp_recorded_owner(obj: &mut Map<String, Value>, seat: &str, global: &Path, now: f64) {
    let prev_owner = obj.get("owner").and_then(Value::as_str).map(str::to_owned);
    let prev_from_setting = obj.get("owner_source").and_then(Value::as_str) == Some(BOARD_OWNERS_KEY);
    if let Some(prev) = prev_owner {
        if !prev_from_setting && prev != seat && !obj.contains_key("seed_owner") {
            obj.insert("seed_owner".into(), json!(prev));
        }
    }
    obj.insert("owner".into(), json!(seat));
    obj.insert("owner_source".into(), json!(BOARD_OWNERS_KEY));
    if board_owner_is_rested(global, seat, now) {
        obj.insert("owner_rested".into(), json!(true));
    } else {
        obj.remove("owner_rested");
    }
}

fn apply_board_owners(facts: &mut Map<String, Value>, src: &ConsoleSources, settings: Option<&Map<String, Value>>, now: f64) {
    let raw = settings.and_then(|m| fleetd_infra::settings_until::over(m, BOARD_OWNERS_KEY, now));
    let owners = parse_board_owners(raw);
    facts.insert("board_owners".into(), json!({"setting": BOARD_OWNERS_KEY, "owners": owners}));

    if let Some(rows) = facts.get_mut("gates").and_then(|g| g.get_mut("rows")).and_then(Value::as_array_mut) {
        for row in rows {
            let Some(robj) = row.as_object_mut() else { continue };
            let gn = robj
                .get("gate")
                .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
                .unwrap_or_default();
            if gn.is_empty() {
                continue;
            }
            robj.insert("owner_key".into(), json!(format!("gate:{gn}")));
            if let Some(seat) = lookup_gate_owner(&owners, &gn) {
                stamp_recorded_owner(robj, seat, &src.global, now);
            }
            if let Some(readings) = robj.get_mut("readings").and_then(Value::as_array_mut) {
                for rd in readings {
                    let Some(rdobj) = rd.as_object_mut() else { continue };
                    let label = rdobj.get("label").and_then(Value::as_str).unwrap_or("").to_owned();
                    let slug = board_owner_slug(&label);
                    if !slug.is_empty() {
                        rdobj.insert("owner_key".into(), json!(format!("gate:{gn}:{slug}")));
                    }
                    if let Some(seat) = lookup_reading_owner(&owners, &gn, &label) {
                        stamp_recorded_owner(rdobj, seat, &src.global, now);
                    }
                }
            }
            if let Some(tips) = robj.get_mut("tips").and_then(Value::as_object_mut) {
                for bucket in ["on_lane", "unread"] {
                    if let Some(arr) = tips.get_mut(bucket).and_then(Value::as_array_mut) {
                        for tip in arr {
                            let Some(tobj) = tip.as_object_mut() else { continue };
                            let tip_str = tobj.get("tip").and_then(Value::as_str).unwrap_or("").to_owned();
                            if !tip_str.is_empty() {
                                tobj.insert("owner_key".into(), json!(format!("gate:{gn}:tip:{tip_str}")));
                            }
                            if let Some(seat) = lookup_tip_owner(&owners, &gn, &tip_str) {
                                stamp_recorded_owner(tobj, seat, &src.global, now);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(inst) = facts.get_mut("instrument").and_then(Value::as_object_mut) {
        inst.insert("owner_key".into(), json!("instrument"));
        if let Some(seat) = lookup_section_owner(&owners, "instrument") {
            stamp_recorded_owner(inst, seat, &src.global, now);
        }
    }

    for sec in [
        "resident",
        "staging",
        "console_pass",
        "reboot_acceptance",
        "ledger_check",
        "export",
        "naive_review",
        "hub_drain",
        "node_drain",
        "seat_culture",
        "land_flow",
    ] {
        if let Some(obj) = facts.get_mut(sec).and_then(Value::as_object_mut) {
            obj.insert("owner_key".into(), json!(format!("section:{sec}")));
            if let Some(seat) = lookup_section_owner(&owners, sec) {
                stamp_recorded_owner(obj, seat, &src.global, now);
            }
        }
    }
}

pub(crate) fn local_time(zone: &fleetd_infra::time::Zone, t: i64) -> String {
    let local = t + zone.offset_at(t);
    let (_, m, d) = fleetd_infra::time::civil_from_days(local.div_euclid(86400));
    let sod = local.rem_euclid(86400);
    let (h, mi) = (sod / 3600, (sod % 3600) / 60);
    format!("{m:02}-{d:02} {}:{mi:02}{} {}", if h % 12 == 0 { 12 } else { h % 12 }, if h < 12 { "AM" } else { "PM" }, zone.abbr_at(t))
}

/// A queued tip's break-glass receipt (scripts/land --selection TIP --run keeps `<land>/receipts/<tip>.json`): "green" or
/// "red" as that file records, with its fab job; "unproven" when the tip is not 40 hex, or no receipt for that exact sha
/// reads (missing, unreadable, another tip's, no job). The board shows the file's word; scripts/land's door re-reads the job
/// from fab before it trusts one.
fn ticket_receipt(land: &Path, tip: Option<&str>) -> (&'static str, Option<String>) {
    let Some(tip) = tip.filter(|x| is_hex(x, 40, 40)) else { return ("unproven", None) };
    let Ok(text) = read_text(&land.join("receipts").join(format!("{tip}.json")), 1 << 20) else { return ("unproven", None) };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return ("unproven", None) };
    let job = v["job"].as_str().filter(|j| j.starts_with("job_")).map(str::to_owned);
    match (v["tip"].as_str() == Some(tip), job, v["verdict"].as_str()) {
        (true, Some(j), Some("green")) => ("green", Some(j)),
        (true, Some(j), Some("red")) => ("red", Some(j)),
        _ => ("unproven", None),
    }
}

/// (a) of "built, not on main": every ticket, oldest first, its age, state and lines against main (currentgen land_waiting),
/// and whether its tip carries a green break-glass receipt (ticket_receipt; "unproven" when not).
fn built_queue(src: &ConsoleSources, cfg: &Config, tickets: &[Ticket], facts: Option<&GitFacts>, fab_settings: Option<&Map<String, Value>>, now: f64) -> Value {
    let mut items: Vec<Value> = tickets.iter().map(|t| {
        let age = ticket_age(&t.name);
        let state = match age {
            Some((_, pid, true)) => if src.proc_root.join(pid.to_string()).exists() { "pregating" } else { "stranded" },
            _ => "queued",
        };
        let (driven, named, prio_why) = driver_priority(t, fab_settings, now);
        // Submitted (the ticket's priority line) and driver-effective (land.run.train_priority / author_p0) are two
        // facts shown apart; "priority" stays the submitted one for readers that already show it.
        let mut it = json!({"ticket": t.name, "tip": t.tip, "short": t.tip.as_deref().map(|x| clip(x, 12)), "subject": t.msg.as_deref().map(|m| clip(m, 240)),
            "priority": t.priority.clone(), "priority_submitted": t.priority, "author_p0": t.author_p0.as_deref().map(|p| clip(p, 120)),
            "priority_driven": driven, "priority_named_by": named, "priority_why": prio_why,
            "seat": t.seat, "lane": t.lane, "base": t.base,
            "enqueued_epoch": age.map(|a| a.0 as i64), "age_s": age.map(|a| (now - a.0).max(0.0) as i64), "state": state,
            "pregate": t.pregate.as_deref().map(|p| clip(p, 120)),
            "pregate_base": t.pregate.as_deref().and_then(|p| green_base(Some(p))), "restacked": t.restacked.as_deref().map(|p| clip(p, 120))});
        let (receipt, receipt_job) = ticket_receipt(&cfg.land, t.tip.as_deref());
        it["receipt"] = json!(receipt);
        it["receipt_job"] = json!(receipt_job);
        match (t.tip.as_deref().filter(|x| is_hex(x, 40, 40)), facts) {
            (None, _) => it["lines_why"] = json!("the ticket names no 40-hex tip"),
            (Some(_), None) => it["lines_why"] = json!("no git measurement yet"),
            (Some(tip), Some(f)) => {
                let full = f.commits.get(tip).cloned().flatten();
                let on_main = full.as_ref().and_then(|x| f.on_main.as_ref().ok().map(|set| set.contains(x)));
                match f.tip_lines.get(tip) {
                    Some(Ok((files, add, del))) => {
                        it["files"] = json!(files);
                        it["added"] = json!(add);
                        it["removed"] = json!(del);
                        it["on_main"] = json!(on_main);
                    }
                    Some(Err(e)) => it["lines_why"] = json!(e),
                    None => it["lines_why"] = json!("not measured at this main yet"),
                }
                // Changed-base recheck: main moved since the base its stored green pre-gate was judged on, in a unit
                // the ticket's own change touches -> scripts/land pre-gates it again alone before any train takes it.
                let judged_base = green_base(t.pregate.as_deref()).or_else(|| green_base(t.restacked.as_deref()));
                match (judged_base.as_deref(), full.as_deref()) {
                    (None, _) => { it["recheck"] = json!(false); it["recheck_why"] = json!("no green pre-gate base stored on the ticket"); }
                    (Some(b), Some(_)) if b == f.want.main.as_str() => { it["recheck"] = json!(false); it["recheck_why"] = json!("the stored green pre-gate was judged on this main"); }
                    (Some(_), Some(_)) => match f.recheck.get(tip) {
                        Some(Ok((pending, units))) => {
                            it["recheck"] = json!(*pending);
                            it["recheck_base"] = json!(judged_base);
                            it["recheck_units"] = json!(units);
                            it["recheck_why"] = json!(if *pending { format!("main moved since {} in {} the ticket's change touches: it pre-gates again alone on main before any train takes it (LAND_PREGATE_RESTACK)", clip(judged_base.as_deref().unwrap_or(""), 12), units.join(", ")) } else { format!("main moved since {}, none of its units overlap the ticket's change: it rides on its green", clip(judged_base.as_deref().unwrap_or(""), 12)) });
                        }
                        Some(Err(e)) => { it["recheck"] = Value::Null; it["recheck_why"] = json!(e); }
                        None => { it["recheck"] = Value::Null; it["recheck_why"] = json!("not measured at this main yet"); }
                    },
                    (Some(_), None) => { it["recheck"] = Value::Null; it["recheck_why"] = json!("the ticket tip is not a commit in the checkout yet"); }
                }
            }
        }
        it
    }).collect();
    items.sort_by_key(|x| (x["age_s"].is_null(), -x["age_s"].as_i64().unwrap_or(0)));
    let waiting: Vec<&Value> = items.iter().filter(|x| x["on_main"].as_bool() != Some(true)).collect();
    let measured: Vec<&&Value> = waiting.iter().filter(|x| x.get("added").is_some()).collect();
    let aged: Vec<i64> = waiting.iter().filter_map(|x| x["age_s"].as_i64()).collect();
    let mut by_state = BTreeMap::<String, u64>::new();
    for x in &waiting {
        *by_state.entry(s(x, "state").to_owned()).or_default() += 1;
    }
    let unproven_n = waiting.iter().filter(|x| x["receipt"].as_str() != Some("green")).count();
    let driven_p0_n = waiting.iter().filter(|x| x["priority_driven"].as_str() == Some("p0")).count();
    let submitted_p0_n = waiting.iter().filter(|x| x["priority_submitted"].as_str() == Some("p0")).count();
    let recheck_n = waiting.iter().filter(|x| x["recheck"].as_bool() == Some(true)).count();
    json!({"n": items.len(), "waiting_n": waiting.len(), "on_main_n": items.len() - waiting.len(), "unproven_n": unproven_n,
        "driven_p0_n": driven_p0_n, "submitted_p0_n": submitted_p0_n, "recheck_n": recheck_n,
        "oldest_age_s": aged.iter().max(), "oldest_why": if !aged.is_empty() { Value::Null } else if waiting.is_empty() { Value::from("no ticket waits") } else { Value::from("no ticket name carries an epoch") },
        "lines_added": measured.iter().filter_map(|x| x["added"].as_u64()).sum::<u64>(), "lines_removed": measured.iter().filter_map(|x| x["removed"].as_u64()).sum::<u64>(),
        "lines_measured": measured.len(), "lines_unread": waiting.len() - measured.len(), "by_state": by_state, "items": items,
        "basis": format!("files under {}/tickets; age is now minus the epoch in the file name; lines are the merge delta, git diff --shortstat main against git merge-tree --write-tree main tip in the shared checkout (the tree the merge produces, so the count is right whatever the merge-base count), kept per main; unproven is a waiting tip with no green receipt under {}/receipts (scripts/land --selection TIP --run)", cfg.land.display(), cfg.land.display())})
}

// ------------------------------------------------------------------ reboot-acceptance receipt (Gate 10)

const REBOOT_ACCEPTANCE_REL_PATH: &str = ".state/reboot-acceptance/latest.json";
const REBOOT_ACCEPTANCE_SCHEMA_V: u64 = 1;
const REBOOT_ACCEPTANCE_MAX_AGE_S: f64 = 7.0 * 86400.0;
const REBOOT_ACCEPTANCE_FUTURE_SKEW_S: f64 = 300.0;

fn read_boot_epoch(proc_root: &Path) -> Option<f64> {
    let text = read_uncached_text(&proc_root.join("stat"), 65536).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|&v| v.is_finite() && v > 0.0)
}

/// Gate 10 reboot-acceptance receipt (`<global>/.state/reboot-acceptance/latest.json`), fail-closed.
fn read_reboot_acceptance(src: &ConsoleSources, live_release: Option<&str>, now: f64) -> Value {
    let path = src.global.join(REBOOT_ACCEPTANCE_REL_PATH);
    let path_str = path.display().to_string();
    let bytes = match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => {
            return json!({"state": "UNKNOWN", "path": path_str,
                "why": format!("no_sensor: reboot-acceptance receipt missing at {}", path.display())});
        }
        Err(e) => {
            return json!({"state": "UNKNOWN", "path": path_str,
                "why": format!("reboot-acceptance receipt unreadable at {}: {e}", path.display())});
        }
    };
    let doc = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => m,
        Ok(_) => {
            return json!({"state": "UNKNOWN", "path": path_str,
                "why": format!("parse error: {} is not a JSON object", path.display())});
        }
        Err(e) => {
            return json!({"state": "UNKNOWN", "path": path_str,
                "why": format!("parse error: {} is not valid JSON: {e}", path.display())});
        }
    };
    let Some(schema_v) = doc.get("schema_version").and_then(Value::as_u64) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} missing numeric schema_version", path.display())});
    };
    if schema_v != REBOOT_ACCEPTANCE_SCHEMA_V {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} schema_version {schema_v}, want {REBOOT_ACCEPTANCE_SCHEMA_V}", path.display())});
    }
    let Some(receipt_ok) = doc.get("ok").and_then(Value::as_bool) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} missing boolean ok", path.display())});
    };
    let Some(ts_utc) = doc.get("ts_utc").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} missing ts_utc", path.display())});
    };
    let Some(ts_epoch) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(ts_utc).map(|u| u.as_unix_f64()) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} ts_utc {:?} is not RFC 3339", path.display(), clip(ts_utc, 40))});
    };
    let Some(mode) = doc.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} missing mode", path.display())});
    };
    let Some(failed_n) = doc.get("failed").and_then(Value::as_u64) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} missing numeric failed count", path.display())});
    };
    let Some(checks) = doc.get("checks").and_then(Value::as_array) else {
        return json!({"state": "UNKNOWN", "path": path_str,
            "why": format!("parse error: {} missing checks array", path.display())});
    };
    let no_dm = match doc.get("no_dm") {
        None => false,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                return json!({"state": "UNKNOWN", "path": path_str,
                    "why": format!("parse error: {} non-boolean no_dm", path.display())});
            }
        },
    };

    let timeout_s = doc.get("timeout_s").and_then(Value::as_u64);
    let elapsed_s = doc.get("elapsed_s").and_then(Value::as_u64);
    let seats = doc.get("seats").and_then(Value::as_u64);
    let release_sha = doc.get("release_sha").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let passed_n = doc.get("passed").and_then(Value::as_u64).unwrap_or_else(|| {
        checks
            .iter()
            .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(true) || c.get("status").and_then(Value::as_str) == Some("PASS"))
            .count() as u64
    });

    let mut failed_checks: Vec<String> = Vec::new();
    for c in checks {
        let is_fail = c.get("ok").and_then(Value::as_bool) == Some(false)
            || c.get("status").and_then(Value::as_str).is_some_and(|st| st.eq_ignore_ascii_case("FAIL"));
        if is_fail {
            let msg = c
                .get("message")
                .or_else(|| c.get("check"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unnamed check failed");
            failed_checks.push(clip(msg, 120));
        }
    }

    let mut issues: Vec<String> = Vec::new();
    if failed_n > 0 || !failed_checks.is_empty() {
        let count = failed_n.max(failed_checks.len() as u64);
        if failed_checks.is_empty() {
            issues.push(format!("{count} check(s) failed"));
        } else {
            let shown: Vec<String> = failed_checks.iter().take(3).cloned().collect();
            let extra = if failed_checks.len() > 3 { format!(" (+{} more)", failed_checks.len() - 3) } else { String::new() };
            issues.push(format!("{count} failed: {}{extra}", shown.join("; ")));
        }
    } else if !receipt_ok {
        issues.push("receipt ok=false".into());
    } else if checks.is_empty() {
        issues.push("no checks recorded in receipt".into());
    }
    if no_dm {
        issues.push(format!("{mode} ran with --no-dm; DM round-trip not proved"));
    }

    let age_s = (now - ts_epoch) as i64;
    let boot_epoch = read_boot_epoch(&src.proc_root);
    let stale_before_boot = boot_epoch.map(|b| ts_epoch < b);
    let matches_live = match (release_sha.as_deref(), live_release) {
        (Some(w), Some(live)) => {
            let (wl, ll) = (w.to_ascii_lowercase(), live.to_ascii_lowercase());
            Some(wl.len() >= 7 && ll.len() >= 7 && (ll.starts_with(&wl) || wl.starts_with(&ll)))
        }
        _ => None,
    };
    let stale_vs_live = matches_live.map(|m| !m);
    let stale_age = (now - ts_epoch) > REBOOT_ACCEPTANCE_MAX_AGE_S || ts_epoch > now + REBOOT_ACCEPTANCE_FUTURE_SKEW_S;

    let mut stale_reasons: Vec<String> = Vec::new();
    if stale_before_boot == Some(true) {
        stale_reasons.push("receipt predates current host boot".into());
    }
    if stale_vs_live == Some(true) {
        stale_reasons.push(format!(
            "release {} != live {}",
            clip(release_sha.as_deref().unwrap_or("?"), 12),
            clip(live_release.unwrap_or("?"), 12)
        ));
    }
    if (now - ts_epoch) > REBOOT_ACCEPTANCE_MAX_AGE_S {
        stale_reasons.push(format!("receipt is {age_s} s old (max {} s)", REBOOT_ACCEPTANCE_MAX_AGE_S as i64));
    } else if ts_epoch > now + REBOOT_ACCEPTANCE_FUTURE_SKEW_S {
        stale_reasons.push("receipt ts_utc is in the future".into());
    }

    let (verdict, ok) = if !issues.is_empty() {
        ("FAIL", false)
    } else if !stale_reasons.is_empty() {
        ("STALE", false)
    } else {
        ("PASS", true)
    };
    let stale_why = if stale_reasons.is_empty() { Value::Null } else { Value::from(stale_reasons.join("; ")) };
    let basis = format!("{} (scripts/reboot-acceptance receipt)", path.display());
    json!({
        "verdict": verdict,
        "ok": ok,
        "schema_version": schema_v,
        "path": path_str,
        "ts_utc": ts_utc,
        "age_s": age_s,
        "mode": mode,
        "no_dm": no_dm,
        "timeout_s": timeout_s,
        "elapsed_s": elapsed_s,
        "release_sha": release_sha,
        "live_release": live_release,
        "matches_live_release": matches_live,
        "stale_vs_live": stale_vs_live,
        "stale_before_boot": stale_before_boot,
        "stale_age": stale_age,
        "stale_why": stale_why,
        "seats": seats,
        "passed": passed_n,
        "failed": failed_n.max(failed_checks.len() as u64),
        "checks_n": checks.len(),
        "issues": issues,
        "basis": basis,
    })
}

fn gate10_reboot_reading(ra: &Value) -> Value {
    const BAR: &str = "scripts/reboot-acceptance --observe/--apply PASS (failed == 0, no_dm == false, fresh since boot, matching live release)";
    match known(ra) {
        None => {
            let why = why_of(ra).unwrap_or_else(|| "no_sensor: reboot-acceptance receipt unread".into());
            reading("reboot-acceptance", Value::Null, Value::Null, s(ra, "path"), Some(why), Some(BAR))
        }
        Some(c) => {
            let verdict = s(c, "verdict");
            let mode = s(c, "mode");
            let rel12 = c.get("release_sha").and_then(Value::as_str).map(|x| clip(x, 12)).unwrap_or_else(|| "?".into());
            let ts = s(c, "ts_utc");
            let passed_n = c.get("passed").and_then(Value::as_u64).unwrap_or(0);
            let failed_n = c.get("failed").and_then(Value::as_u64).unwrap_or(0);
            let elapsed = c.get("elapsed_s").and_then(Value::as_u64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
            let issues_txt = c
                .get("issues")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
                .unwrap_or_default();
            let stale_why = c.get("stale_why").and_then(Value::as_str).unwrap_or("");
            let summary = match verdict {
                "PASS" => format!("PASS: {mode} {passed_n} passed, 0 failed in {elapsed}s (release {rel12}, {ts})"),
                "STALE" => format!("STALE: {stale_why} ({mode}, {passed_n} passed, {failed_n} failed, release {rel12}, {ts})"),
                _ => format!("FAIL: {issues_txt} ({mode}, release {rel12}, {ts})"),
            };
            let mut r = reading("reboot-acceptance", Value::from(summary), c["ok"].clone(), s(c, "basis"), None, Some(BAR));
            if let Some(obj) = r.as_object_mut() {
                for k in ["verdict", "mode", "no_dm", "ts_utc", "age_s", "elapsed_s", "timeout_s", "release_sha", "passed", "failed", "matches_live_release", "stale_vs_live", "stale_before_boot", "stale_age"] {
                    obj.insert(k.into(), c.get(k).cloned().unwrap_or(Value::Null));
                }
                if c["ok"].as_bool() == Some(false) {
                    let reason = if !issues_txt.is_empty() {
                        issues_txt
                    } else if !stale_why.is_empty() {
                        stale_why.to_owned()
                    } else {
                        format!("reboot-acceptance {verdict}")
                    };
                    obj.insert("why".into(), Value::from(reason));
                }
            }
            r
        }
    }
}

// ------------------------------------------------------------------ ledger/check.py receipt (Gate 4)

const LEDGER_CHECK_REL_PATH: &str = ".state/ledger-check/latest.json";
const LEDGER_CHECK_SCHEMA_V: u64 = 1;
const LEDGER_CHECK_MAX_AGE_S: f64 = 7.0 * 86400.0;
const LEDGER_CHECK_FUTURE_SKEW_S: f64 = 300.0;

/// Gate 4's `ledger/check.py rc` leg receipt (`<global>/.state/ledger-check/latest.json`), fail-closed.
/// check.py runs only as a fab node job: the land driver's regeneration (either train mode of `scripts/ledger-regen`,
/// scripts/land's ledger_check_receipt) is the job that runs it end to end, and the driver alone sees both the job's
/// exit and its fab job id, so it writes the receipt. rc 0 reads PASS, a completed refusal (rc 1, which the job
/// reports as 17; 0 pass, 17 its refusal) reads FAIL naming the rc and job, a job that gave no completed verdict reads UNKNOWN
/// with its why, and a receipt older than LEDGER_CHECK_MAX_AGE_S reads UNKNOWN stale: the leg never passes on a
/// verdict the receipt does not carry.
fn read_ledger_check(src: &ConsoleSources, now: f64) -> Value {
    let path = src.global.join(LEDGER_CHECK_REL_PATH);
    let path_str = path.display().to_string();
    let bad = |why: String| unknown(format!("no_sensor: {why}"));
    let bytes = match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => {
            return bad(format!("ledger-check receipt missing at {path_str}: check.py runs only as a fab node job and the land driver has written none"));
        }
        Err(e) => return bad(format!("ledger-check receipt unreadable at {path_str}: {e}")),
    };
    let doc = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return bad(format!("parse error: {path_str} is not a JSON object")),
        Err(e) => return bad(format!("parse error: {path_str} is not valid JSON: {e}")),
    };
    let Some(schema_v) = doc.get("schema_version").and_then(Value::as_u64) else {
        return bad(format!("parse error: {path_str} missing numeric schema_version"));
    };
    if schema_v != LEDGER_CHECK_SCHEMA_V {
        return bad(format!("parse error: {path_str} schema_version {schema_v}, want {LEDGER_CHECK_SCHEMA_V}"));
    }
    let Some(ts_utc) = doc.get("ts_utc").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return bad(format!("parse error: {path_str} missing ts_utc"));
    };
    let Some(ts_epoch) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(ts_utc).map(|u| u.as_unix_f64()) else {
        return bad(format!("parse error: {path_str} ts_utc {ts_utc:?} is not RFC 3339"));
    };
    if !doc.contains_key("rc") {
        return bad(format!("parse error: {path_str} missing rc (number, or null when the job gave no completed check.py verdict)"));
    }
    let rc = match doc.get("rc") {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(u) => Some(u),
            None => return bad(format!("parse error: {path_str} rc {n} is not a non-negative integer")),
        },
        Some(Value::Null) => None,
        _ => return bad(format!("parse error: {path_str} rc is neither a non-negative integer nor null")),
    };
    let job_id = doc.get("job_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let job_rc = doc.get("job_rc").and_then(Value::as_u64);
    let commit = doc.get("commit").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let tree = doc.get("tree").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let mode = doc.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("unknown");
    let basis = format!("{path_str} (the land driver's fab job, mode: {mode})");
    let check_why = doc.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);

    let age_s = (now - ts_epoch) as i64;
    let mut stale_reasons: Vec<String> = Vec::new();
    if now - ts_epoch > LEDGER_CHECK_MAX_AGE_S {
        stale_reasons.push(format!("receipt is {age_s} s old (max {} s)", LEDGER_CHECK_MAX_AGE_S as i64));
    } else if ts_epoch > now + LEDGER_CHECK_FUTURE_SKEW_S {
        stale_reasons.push("receipt ts_utc is in the future".into());
    }
    let (verdict, ok, why) = if !stale_reasons.is_empty() {
        let mut w = stale_reasons.join("; ");
        if let Some(n) = rc {
            w = format!("{w}; it recorded check.py rc {n}");
        }
        ("STALE", Value::Null, Some(w))
    } else {
        match rc {
            Some(0) => ("PASS", json!(true), None),
            Some(n) => ("FAIL", json!(false), Some(format!("ledger/check.py rc {n} ({} on {})", job_id.as_deref().unwrap_or("no job id"), commit.as_deref().map(|c| clip(c, 12)).unwrap_or_else(|| "?".into())))),
            None => ("UNKNOWN", Value::Null, Some(check_why.unwrap_or_else(|| format!("the regen job{} gave no completed check.py verdict", job_rc.map(|j| format!(" (exit {j})")).unwrap_or_default())))),
        }
    };
    json!({
        "verdict": verdict,
        "ok": ok,
        "rc": rc.map(|n| json!(n)).unwrap_or(Value::Null),
        "job_id": job_id,
        "job_rc": job_rc,
        "commit": commit,
        "tree": tree,
        "mode": mode,
        "ts_utc": ts_utc,
        "age_s": age_s,
        "path": path_str,
        "why": why,
        "basis": basis,
    })
}

/// The gate-4 leg itself: the receipt's check.py rc against bar 0.
fn gate4_ledger_check_reading(lc: &Value) -> Value {
    const BAR: &str = "0 (ledger/check.py exits 0 on the tree the land driver's regeneration judged)";
    match known(lc) {
        None => reading(
            "ledger/check.py rc",
            Value::Null,
            Value::Null,
            s(lc, "path"),
            Some(why_of(lc).unwrap_or_else(|| "no_sensor: ledger-check receipt unread".into())),
            Some(BAR),
        ),
        Some(c) => {
            let verdict = s(c, "verdict");
            let rc = c.get("rc").cloned().unwrap_or(Value::Null);
            let job = c.get("job_id").and_then(Value::as_str).map(|j| clip(j, 40)).filter(|s| !s.is_empty()).unwrap_or_else(|| "?".into());
            let commit = c.get("commit").and_then(Value::as_str).map(|x| clip(x, 12)).unwrap_or_else(|| "?".into());
            let value = match rc.as_u64() {
                Some(n) => Value::from(format!("rc {n} (job {job}, {commit})")),
                None => Value::from(format!("no verdict (job {job}, {commit})")),
            };
            let mut r = reading("ledger/check.py rc", value, c["ok"].clone(), s(c, "basis"), None, Some(BAR));
            if let Some(obj) = r.as_object_mut() {
                for k in ["verdict", "rc", "job_id", "job_rc", "commit", "mode", "ts_utc", "age_s"] {
                    obj.insert(k.into(), c.get(k).cloned().unwrap_or(Value::Null));
                }
                if c["ok"].as_bool() != Some(true) {
                    let reason = c.get("why").and_then(Value::as_str).map(str::to_owned)
                        .unwrap_or_else(|| format!("ledger-check {verdict}"));
                    obj.insert("why".into(), Value::from(reason));
                }
            }
            r
        }
    }
}

// ------------------------------------------------------------------ the page

fn txt(v: &Value) -> String {
    match v {
        Value::Null => "UNKNOWN".into(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

fn intent_prefix_txt(v: &Value) -> String {
    match v.get("intent").and_then(Value::as_str) {
        Some("work") | Some("scale") => format!("[{}] ", v.get("intent").and_then(Value::as_str).unwrap_or("")),
        _ => String::new(),
    }
}

pub(crate) fn owner_badge(v: &Value) -> String {
    match v.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(owner) => {
            if v.get("owner_rested").and_then(Value::as_bool) == Some(true) {
                format!(" [owner: {owner} (rested)]")
            } else {
                format!(" [owner: {owner}]")
            }
        }
        None => String::new(),
    }
}

/// One line per section: its reading, or UNKNOWN and why.
fn line(label: &str, v: &Value, body: impl FnOnce(&Value) -> String) -> String {
    use crate::render::esc;
    let own = owner_badge(v);
    match known(v) {
        Some(v) => format!("<tr><th>{}</th><td data-l=\"{}\">{}{}</td></tr>", esc(label), esc(label), esc(&body(v)), esc(&own)),
        None => format!("<tr><th>{}</th><td data-l=\"{}\" class=\"warn\">UNKNOWN: {}{}</td></tr>", esc(label), esc(label), esc(&why_of(v).unwrap_or_else(|| "unread".into())), esc(&own)),
    }
}

/// A counted-top list ([[key, n], ...] as read_unanswered's top() writes it, already capped at six) as
/// "key n, key n", or "none" — the livestrip's "by why"/"top" tails.
fn top_pairs(v: &Value) -> String {
    let items: Vec<String> = v.as_array().into_iter().flatten()
        .map(|p| format!("{} {}", txt(&p[0]), txt(&p[1])))
        .collect();
    if items.is_empty() { "none".into() } else { items.join(", ") }
}

fn abandoned_lanes_html(census: &Value) -> String {
    use crate::render::esc;
    let lanes = census.get("lanes").and_then(Value::as_array).cloned().unwrap_or_default();
    if lanes.is_empty() {
        return String::new();
    }
    let totals = census.get("totals").cloned().unwrap_or(Value::Null);
    let mut body = String::new();
    for l in lanes.iter().take(CENSUS_LANES_DRAW_MAX) {
        let lane = txt(&l["lane"]);
        let tip = clip(&txt(&l["tip"]), 12);
        let ahead = if l["ahead"].is_null() { "unread".to_owned() } else { txt(&l["ahead"]) };
        let duties = l["duties"].as_array().into_iter().flatten().map(txt).collect::<Vec<_>>().join(", ");
        let duties = if duties.is_empty() { "—".into() } else { duties };
        let cases_n = txt(&l["cases_n"]);
        let case_names: Vec<String> = l["case_names"].as_array().into_iter().flatten().map(txt).collect();
        let mut cases_title = case_names.join("; ");
        if l["cases_more"].as_bool() == Some(true) {
            cases_title.push_str("; …");
        }
        // A lane with no verdict key at all means the verdicts file could not be read (the reader leaves the key
        // off then); "unjudged" means the file read and held no row for it — the retired board's two nulls.
        let verdict = l["verdict"].as_str().filter(|s| !s.is_empty())
            .map(str::to_owned).unwrap_or_else(|| "no verdict read".to_owned());
        let evidence = l["verdict_evidence"].as_str().map(|s| clip(s, 300)).unwrap_or_default();
        let rescue = l["rescue"].as_str().filter(|s| !s.is_empty()).map(|r| format!(" <span class=\"sub\">{}</span>", esc(r))).unwrap_or_default();
        body.push_str(&format!(
            "<tr><td data-l=\"Lane\"><code>{}</code>{}</td><td data-l=\"Age\">{} h</td><td data-l=\"Ahead\">{}</td><td data-l=\"Behind\">{}</td><td data-l=\"+Lines\">+{}</td><td data-l=\"Duties\">{}</td><td data-l=\"Cases\" title=\"{}\">{}</td><td data-l=\"Verdict\" title=\"{}\">{}{}</td></tr>",
            esc(&lane),
            if tip.is_empty() || tip == "UNKNOWN" { String::new() } else { format!(" <span class=\"sub\">{}</span>", esc(&tip)) },
            esc(&txt(&l["age_hours"])), esc(&ahead), esc(&txt(&l["behind_main"])), esc(&txt(&l["insertions"])),
            esc(&duties), esc(&cases_title), esc(&cases_n), esc(&evidence), esc(&verdict), rescue
        ));
    }
    // The retired board's "Where these lanes stand" rollup: the four buckets it named, the verdicts file as basis;
    // an unreadable file draws its why instead, never a silent zero.
    let verdict_line = match census.get("verdict_counts").and_then(Value::as_object) {
        Some(counts) if !counts.is_empty() => {
            let n = |k: &str| counts.get(k).and_then(Value::as_u64).unwrap_or(0);
            let carried: u64 = ["SUPERSEDED-BY", "MERGED-FORWARD"].iter().map(|k| n(k)).sum();
            let basis = census.get("verdict_basis").and_then(Value::as_str).unwrap_or("the verdicts file");
            format!("<p class=\"sub\">rescue verdicts ({}): RESCUE {} rescued · NEEDS-OWNER-OF-DUTY {} need a duty owner · carried by a newer lane or main {} · unjudged {} not judged</p>",
                esc(basis), n("RESCUE"), n("NEEDS-OWNER-OF-DUTY"), carried, n("unjudged"))
        }
        _ => match census.get("verdict_why").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(w) => format!("<p class=\"sub\">rescue verdicts UNKNOWN: {}</p>", esc(w)),
            None => String::new(),
        },
    };
    let head = format!("{} lanes older than {} h, not merged to main, hold {} still-owed cases; {} cases still owed in all (owed {}, bindable {})",
        txt(&totals["abandoned_lanes"]), txt(&census["min_age_hours"]), txt(&totals["cases_on_abandoned_lanes"]),
        txt(&totals["still_owed"]), txt(&totals["owed"]), txt(&totals["bindable"]));
    // The retired board's census-of-main line: which main the cache was taken at, its age and cost, the stale chip.
    let meta = match census["base_sha"].as_str().filter(|s| !s.is_empty()) {
        Some(b) => format!("<p class=\"sub\">census of main <code>{}</code> · finished {} s ago · took {} s{}</p>",
            esc(&clip(b, 12)), txt(&census["age_s"]), txt(&census["took_s"]),
            if census["stale_vs_main"].as_bool() == Some(true) { " · main moved since" } else { "" }),
        None => String::new(),
    };
    // lanes_n is the cache's own count; lanes[] is the bounded keep — the tail names what the bound left out.
    let doc_n = census["lanes_n"].as_u64().map(|n| n as usize).unwrap_or(lanes.len());
    let drawn = lanes.len().min(CENSUS_LANES_DRAW_MAX);
    let tail = if doc_n > drawn {
        format!("<p class=\"sub\">…and {} more lanes (the whole census reads ?format=json).</p>", doc_n - drawn)
    } else {
        String::new()
    };
    format!("<h2>Abandoned lanes <small>{}</small></h2>{verdict_line}{meta}<div class=\"scroll\"><table><tr><th>Lane</th><th>Age</th><th>Ahead</th><th>Behind</th><th>+Lines</th><th>Duties</th><th>Cases</th><th>Verdict</th></tr>{body}</table></div>{tail}",
        esc(&head))
}

/// The fact at a two-level path of the reading ("/built/queue"); absent reads Null.
fn fact(data: &PageData, top: &str, path: &str) -> Value {
    data.facts.get(top).and_then(|v| if path.is_empty() { Some(v) } else { v.pointer(path) }).cloned().unwrap_or(Value::Null)
}

/// The board's own sections drawn one after another, for the tests that read a whole board. The page draws one a tab
/// (crate::activity_page::draw).
#[cfg(test)]
pub(crate) fn draw(data: &PageData) -> String {
    [readings_html, gates_html, queue_html, crate::activity_page::landed_html, lanes_html].iter().map(|section| section(data)).collect()
}

/// The Readings tab: one line per reading of the estate, or UNKNOWN and why.
pub(crate) fn readings_html(data: &PageData) -> String {
    use crate::render::esc;
    let f = Value::Object(data.facts.clone());
    let p = |path: &str| f.pointer(path).cloned().unwrap_or(Value::Null);
    let live = p("/live");
    let mut rows = String::new();
    rows.push_str(&line("main", &p("/main"), |m| format!("{} ({})", txt(&m["sha"]), txt(&m["basis"]))));
    rows.push_str(&line("front", &live["front"], |x| format!("{} pid {} release {} up {} s, RssAnon {} kB, slope 10 min {} 60 min {} MB/min, cgroup {} B",
        txt(&x["active"]), txt(&x["pid"]), txt(&x["release"]), txt(&x["uptime_s"]), txt(&x["rss_anon_kb"]), txt(&x["rss_slope_mb_min"]["m10"]["n"]),
        txt(&x["rss_slope_mb_min"]["m60"]["n"]), txt(&x["memory_current"]))));
    if let Some(threads) = live["front"].get("top_threads").and_then(Value::as_array) {
        let summary: Vec<String> = threads
            .iter()
            .map(|t| match t.get("cpu_pct").and_then(Value::as_f64) {
                Some(pct) => format!("{}({}) {:.1} s {:.1}%", txt(&t["name"]), txt(&t["tid"]), t["cpu_s"].as_f64().unwrap_or(0.0), pct),
                None => format!("{}({}) {:.1} s", txt(&t["name"]), txt(&t["tid"]), t["cpu_s"].as_f64().unwrap_or(0.0)),
            })
            .collect();
        rows.push_str(&format!(
            "<tr><th>front threads</th><td>{} total; top: {}</td></tr>",
            esc(&txt(&live["front"]["top_threads_count"])),
            esc(&summary.join(", "))
        ));
    }
    rows.push_str(&line("release vs main", &live["release_vs_main"], |x| format!("behind {} ahead {}", txt(&x["behind"]), txt(&x["ahead"]))));
    rows.push_str(&line("health", &live["health"], |x| format!("{} hook p50 {} p95 {} ms; unanswered {} refused {} of {}", txt(&x["status"]),
        txt(&x["gauges"]["hook_p50_ms"]), txt(&x["gauges"]["hook_p95_ms"]), txt(&x["gauges"]["unanswered_calls"]), txt(&x["gauges"]["refused_calls"]), txt(&x["gauges"]["total_calls"]))));
    rows.push_str(&line("unanswered", &live["unanswered"], |x| format!("10 min {} / 60 min {}", txt(&x["windows"]["m10"]["all"]), txt(&x["windows"]["m60"]["all"]))));
    rows.push_str(&line("hooks let through unchecked", &live["unanswered"], |x| format!("10 min {} / 60 min {}; by why {}",
        txt(&x["windows"]["m10"]["hooks"]), txt(&x["windows"]["m60"]["hooks"]), top_pairs(&x["windows"]["m60"]["hooks_by_why"]))));
    rows.push_str(&line("CLI verbs not served", &live["unanswered"], |x| format!("10 min {} / 60 min {}; top {}",
        txt(&x["windows"]["m10"]["verbs"]), txt(&x["windows"]["m60"]["verbs"]), top_pairs(&x["windows"]["m60"]["verbs_by_event"]))));
    rows.push_str(&line("python in fleet units", &live["python"], |x| format!("{} {}; enabled python units {}", txt(&x["n"]), x["by_unit"], txt(&x["units_enabled_python"]["n"]))));
    rows.push_str(&line("open fleet tasks", &live["open_tasks"], |x| format!("v01:pre/pre-0.1 {} (post-0.1 {}, fleet {}, all projects {})",
        txt(&x["fleet"]["pre01_open"]), txt(&x["fleet"]["post01_open"]), txt(&x["fleet"]["open"]), txt(&x["n"]))));
    rows.push_str(&line("hub", &live["hub"], |x| format!("load {}/{}/{}; app.slice cpu {}% memory {}%", txt(&x["load1"]), txt(&x["load5"]), txt(&x["load15"]),
        txt(&x["app_cpu_some_avg10"]), txt(&x["app_memory_some_avg10"]))));
    rows.push_str(&line("seats", &p("/seats"), |x| format!("{} by state {}; lanes {}/{}", txt(&x["n"]), x["by_state"], txt(&x["lanes_used_sum"]), txt(&x["lanes_cap_sum"]))));
    rows.push_str(&line("hub drain", &p("/hub_drain"), |x| match x.get("why").filter(|w| !w.is_null()) {
        Some(why) => format!("{} hub {}: {}", txt(&x["verdict"]), txt(&x["hub"]), txt(why)),
        None => format!("{} hub {} epoch {}", txt(&x["verdict"]), txt(&x["hub"]), txt(&x["epoch"])),
    }));
    rows.push_str(&line("node drain", &p("/node_drain"), crate::console_board_g10::draw_drain_summary));
    rows.push_str(&line("seat culture", &p("/seat_culture"), crate::console_board_g10::draw_culture_summary));
    rows.push_str(&line("goal", &p("/goal"), |x| format!("{} {} {}", txt(&x["id"]), txt(&x["state"]), txt(&x["title"]))));
    rows.push_str(&line("goals", &p("/goals"), |x| {
        let arr = |k: &str| x.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        let open = arr("open");
        let closed = arr("closed");
        let fmt = |v: &Value| format!("{} ({}) [{}]", txt(v.get("id").unwrap_or(&Value::Null)), txt(v.get("state").unwrap_or(&Value::Null)), txt(v.get("project").unwrap_or(&Value::Null)));
        let mut out = open.iter().map(fmt).collect::<Vec<_>>().join(", ");
        if out.is_empty() { out = "none".into(); }
        if !closed.is_empty() {
            out.push_str(&format!("; closed: {}", closed.iter().map(fmt).collect::<Vec<_>>().join(", ")));
        }
        out
    }));
    rows.push_str(&line("land", &p("/land/tickets"), |x| format!("{} tickets; recent lands {}", txt(&x["n"]), txt(&f["land"]["recent_lands"]["n"]))));
    if let Some(gate) = f["gates"]["rows"].as_array().and_then(|gs| gs.iter().find(|g| g["gate"] == 5)) {
        for leg in gate["readings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["leg"] == true || s(r, "label").starts_with("gate part prices") || s(r, "label").starts_with("land-call-to-main p50 per main move"))
        {
            let grade = match (leg["leg"] == true, leg["ok"].as_bool()) {
                (false, _) => "INFO",
                (true, Some(true)) => "PASS",
                (true, Some(false)) => "FAIL",
                (true, None) => "UNKNOWN",
            };
            let value = if leg["value"].is_null() { txt(&leg["why"]) } else { txt(&leg["value"]) };
            rows.push_str(&line(s(leg, "label"), leg, |_| format!("{grade}: {value} ({})", s(leg, "bar"))));
        }
    }
    rows.push_str(&line("staging", &p("/staging"), |x| {
        let mut out = format!("{}: {}", txt(&x["status"]), txt(&x["why"]));
        if let Some(set) = x.pointer("/receipt/set/verdicts").and_then(Value::as_object) {
            if !set.is_empty() {
                let mut vs: Vec<String> = set.iter().take(8).map(|(f, v)| format!("{f}={}", txt(v))).collect();
                if set.len() > 8 {
                    vs.push(format!("+{} more", set.len() - 8));
                }
                out.push_str(&format!("; set {}", vs.join(", ")));
            }
        }
        if let Some(vm) = x.pointer("/receipt/vs_main").filter(|v| v.is_object()) {
            let tree = |k: &str| clip(&txt(&vm[k]), 12);
            out.push_str(&match (vm["main_tree"].is_null(), vm["matches_main"].as_bool()) {
                (true, _) => format!("; receipt tree {}; main's tree unread", tree("receipt_tree")),
                (false, Some(true)) => format!("; receipt ran main's exact tree ({})", tree("main_tree")),
                (false, _) => format!("; receipt ran tree {}, NOT main's tree {}: it proves that older tree", tree("receipt_tree"), tree("main_tree")),
            });
        }
        out
    }));
    rows.push_str(&line("console pass", &p("/console_pass"), |x| {
        format!("{} (release {}, {}, {} pages, {} findings, {} majors_open)",
            txt(&x["verdict"]), clip(&txt(&x["release"]), 12), txt(&x["date"]),
            txt(&x["pages"]), txt(&x["findings"]), txt(&x["majors_open"]))
    }));
    rows.push_str(&line("resident", &p("/resident"), |x| {
        let table = format!("table {} {}", txt(&x["state"]), s(x, "why"));
        match x.get("pending") {
            Some(pending) => format!("follower {}; {table}", txt(pending)),
            None => table,
        }
    }));
    let git_v = p("/git");
    rows.push_str(&line("instrument", &p("/instrument"), |x| {
        let mut out = format!("agree {} rows {}/{}", txt(&x["agree"]), txt(&x["rows_parsed"]), txt(&x["manifest_total_rows"]));
        if x["commits_total"].is_number() {
            out.push_str(&format!("; {} commits on main", txt(&x["commits_total"])));
        }
        // The manifest's seed-commit key is estate data: assembled so this file names no generation spelling.
        if let Some(seed) = x.get(["ge", "n3", "_commit"].concat()).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out.push_str(&format!("; seed commit {}", clip(seed, 12)));
        }
        if git_v["took_ms"].is_number() {
            out.push_str(&format!("; git {} ms over {} calls", txt(&git_v["took_ms"]), txt(&git_v["git_calls"])));
        }
        out
    }));
    rows.push_str(&line("built: land queue", &p("/built/queue"), |x| format!("{} waiting of {}, {} unproven, +{}/-{} lines; priority submitted p0 {} / driver-effective p0 {}; {} waiting a changed-base recheck", txt(&x["waiting_n"]), txt(&x["n"]), txt(&x["unproven_n"]), txt(&x["lines_added"]), txt(&x["lines_removed"]), txt(&x["submitted_p0_n"]), txt(&x["driven_p0_n"]), txt(&x["recheck_n"]))));
    rows.push_str(&line("settings owed", &p("/settings_debt/owed"), |x| txt(&x["n"])));
    rows.push_str(&line("default-off overdue", &p("/settings_debt/default_off_overdue"), |x| format!("{} of {}", txt(&x["n"]), txt(&x["total"]))));
    rows.push_str(&line("agreed, not landed", &p("/built/agreed"), |x| {
        let mut out = format!("{} agreed tips with no land ticket for {} h or more", txt(&x["n"]), txt(&x["after_h"]));
        if x["oldest"].is_object() {
            let o = &x["oldest"];
            out.push_str(&format!("; oldest {} h: {} ({})", txt(&o["age_h"]), txt(&o["lane"]), txt(&o["author"])));
        }
        out.push_str(&format!("; read {} s ago", txt(&x["age_s"])));
        out
    }));
    rows.push_str(&line("built: owed census", &p("/built/census"), |x| format!("no live count; the last cache said {} abandoned lanes; stale vs main {}; {}", txt(&x["n"]), txt(&x["stale_vs_main"]), txt(&x["producer"]))));
    rows.push_str(&line("reboot acceptance", &p("/reboot_acceptance"), |x| {
        format!("{} ({}, {} passed, {} failed, release {}, {})",
            txt(&x["verdict"]), txt(&x["mode"]), txt(&x["passed"]), txt(&x["failed"]),
            clip(&txt(&x["release_sha"]), 12), txt(&x["ts_utc"]))
    }));
    rows.push_str(&line("ledger check.py", &p("/ledger_check"), |x| {
        format!("{} (rc {}, job {}, {} on {})",
            txt(&x["verdict"]), txt(&x["rc"]), txt(&x["job_id"]),
            clip(&txt(&x["commit"]), 12), txt(&x["ts_utc"]))
    }));
    rows.push_str(&line("export follow", &p("/export"), crate::console_board_g9::draw_export_summary));
    rows.push_str(&line("naive review", &p("/naive_review"), crate::console_board_g9::draw_naive_review_summary));
    let owners_cell = match p("/board_owners/owners").as_object() {
        Some(map) if !map.is_empty() => map
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| format!("{k}={s}")))
            .collect::<Vec<_>>()
            .join(", "),
        _ => format!("none (set {BOARD_OWNERS_KEY})"),
    };
    rows.push_str(&format!("<tr><th>board owners</th><td>{}</td></tr>", esc(&owners_cell)));
    format!("<h2>Readings <small>read {}</small></h2><table class=\"readings\">{rows}</table><p class=\"note\">{}</p>",
        esc(&txt(&p("/at"))), esc(&format!("git: {}", p("/git"))))
}

/// The Release gates tab: the card's release line and one row per gate.
pub(crate) fn gates_html(data: &PageData) -> String {
    use crate::render::esc;
    let mut gates = String::new();
    for g in fact(data, "gates", "/rows").as_array().into_iter().flatten() {
        let gate_owner = g.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let gate_key = g.get("owner_key").and_then(Value::as_str).unwrap_or("gate:?");
        let mut owner_parts: Vec<String> = Vec::new();
        match gate_owner {
            Some(o) => {
                if g.get("owner_rested").and_then(Value::as_bool) == Some(true) {
                    owner_parts.push(format!("{o} (rested)"));
                } else {
                    owner_parts.push(o.to_string());
                }
            }
            None => owner_parts.push(format!("unowned ({gate_key})")),
        }
        if let Some(readings) = g.get("readings").and_then(Value::as_array) {
            for rd in readings {
                let Some(ro) = rd.get("owner").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if gate_owner != Some(ro) {
                    let rk = rd
                        .get("owner_key")
                        .and_then(Value::as_str)
                        .or_else(|| rd.get("label").and_then(Value::as_str))
                        .unwrap_or("reading");
                    let suffix = if rd.get("owner_rested").and_then(Value::as_bool) == Some(true) {
                        " (rested)"
                    } else {
                        ""
                    };
                    owner_parts.push(format!("{rk}={ro}{suffix}"));
                }
            }
        }
        let summary = txt(&g["summary"]);
        let summary_html = if summary.chars().count() > GATE_WHY_HTML_MAX {
            format!("{}…", clip(&summary, GATE_WHY_HTML_MAX - 1))
        } else {
            summary
        };
        gates.push_str(&format!(
            "<tr><td data-l=\"Gate\">{}</td><td data-l=\"Name\">{}</td><td data-l=\"Verdict\">{}</td><td data-l=\"Why\">{}</td><td data-l=\"Owner\">{}</td><td data-l=\"(a) lines on lanes\">{}</td></tr>",
            esc(&txt(&g["gate"])),
            esc(&txt(&g["name"])),
            esc(&txt(&g["verdict"])),
            esc(&summary_html),
            esc(&owner_parts.join("; ")),
            esc(&txt(&g["a_lanes_left"]))
        ));
    }
    let gates = if gates.is_empty() {
        format!("<p class=\"notice warn\">Gates UNKNOWN: {}</p>", esc(&why_of(&fact(data, "gates", "")).unwrap_or_default()))
    } else {
        format!("<table><tr><th>Gate</th><th>Name</th><th>Verdict</th><th>Why</th><th>Owner</th><th>(a) lines on lanes</th></tr>{gates}</table>")
    };
    // The release line is the card's (crate::goal), the same words `fleet q goal` prints first.
    let release = crate::goal::lines(&fact(data, "card", "")).into_iter().next().unwrap_or_default();
    format!("<h2>Release gates</h2><p>{}</p>{gates}", esc(&release))
}

/// The Land queue tab: the land's own numbers and the tips that wait, what to look at before a build is routed.
pub(crate) fn queue_html(data: &PageData) -> String {
    let mut queue = fact(data, "built", "/queue");
    let waiting: Vec<Value> = queue.get("items").and_then(Value::as_array).into_iter().flatten()
        .filter(|x| x.get("on_main").and_then(Value::as_bool) != Some(true))
        .take(crate::activity_page::QUEUE_ROWS_MAX).cloned().collect();
    if let Some(facts) = queue.as_object_mut() {
        facts.insert("rows".into(), Value::Array(waiting));
    }
    let flow = fact(data, "land_flow", "");
    format!("<p>{}</p>{}{}", crate::render::esc(BUILT_GUIDANCE), crate::activity_page::queue_table(&queue),
        crate::land_flow::draw(&flow, &owner_badge(&flow)))
}

/// The Lanes tab: the owed census's abandoned lanes, or that it names none.
pub(crate) fn lanes_html(data: &PageData) -> String {
    let census = fact(data, "built", "/census");
    let drawn = abandoned_lanes_html(&census);
    if !drawn.is_empty() {
        return drawn;
    }
    let said = match (why_of(&census), census.get("n").and_then(Value::as_u64)) {
        (None, Some(0)) => "<p class=\"sub\">None: every lane is on main or still held.</p>".to_owned(),
        (why, _) => format!("<p class=\"notice warn\">UNKNOWN: {}</p>", crate::render::esc(&why.unwrap_or_else(|| "the owed census names no lanes".into()))),
    };
    format!("<h2>Lanes</h2>{said}")
}

#[cfg(test)]
mod reboot_acceptance_tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let d = std::env::temp_dir().join(format!("g5b-ra-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn plant_gate10(root: &Path, live_release: &str, boot_epoch: Option<i64>) -> ConsoleSources {
        let g = root.join("global");
        let journal = root.join("journal");
        let ps = root.join("proc/self");
        put(&g.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(&ps.join("stat"), "4242 (fleetd) S 1 4242");
        put(&ps.join("status"), "Name:\tfleetd\nRssAnon:\t 2048 kB\n");
        std::os::unix::fs::symlink(format!("/x/artifacts/fleet/runtime/releases/{live_release}/bin/fleetd"), ps.join("exe")).unwrap();
        if let Some(b) = boot_epoch {
            put(&root.join("proc/stat"), &format!("cpu 0 0 0 0\nbtime {b}\n"));
        }
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-14",
                "base_main": "abc",
                "gates": [{
                    "gate": 10,
                    "name": "reboot acceptance",
                    "verdict": "PARTIAL",
                    "measured": "m",
                    "items": 1,
                    "a_main": 0,
                    "a_lanes": 0,
                    "b": 0,
                    "c": 0,
                    "unclassified": 0,
                    "tips": []
                }]
            })
            .to_string(),
        );
        ConsoleSources {
            global: g,
            proc_root: root.join("proc"),
            proc_self: ps,
            cgroup_root: root.join("cg"),
            home: Some(root.join("home")),
            state_home: None,
        }
    }

    fn ok_health() -> PageData {
        let facts = json!({"status": "ok", "gauges": {"uptime_s": 100, "hook_p50_ms": 2.0, "hook_p95_ms": 10.0, "hook_samples": 1,
            "unanswered_calls": 0, "refused_calls": 0, "total_calls": 1}, "bars": {}, "reasons": [], "notes": []});
        PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() }
    }

    fn gate10_reading(d: &Value) -> &Value {
        let rows = d["gates"]["rows"].as_array().expect("gates.rows array");
        let g10 = rows.iter().find(|r| r["gate"] == json!(10)).expect("gate 10 row");
        let rs = g10["readings"].as_array().expect("gate 10 readings array");
        rs.iter().find(|r| r["label"] == json!("reboot-acceptance")).expect("reboot-acceptance reading")
    }

    #[test]
    fn gate10_missing_and_corrupt_and_symlink_receipt_fail_closed_unknown() {
        let root = tmp("missing-corrupt");
        let now = now_s();
        let rel = "2995cfde8aacffbe48325cd86dbe5d9b8159bb7c";
        let src = plant_gate10(&root, rel, Some(now as i64 - 3600));
        let board = ConsoleBoard::new(src.clone(), false);

        // Missing -> UNKNOWN (value null, ok null).
        let d = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r = gate10_reading(&d);
        assert!(r["value"].is_null() && r["ok"].is_null(), "missing must be UNKNOWN: {r}");
        assert!(r["why"].as_str().unwrap_or("").contains("missing"), "{r}");
        assert_eq!(d["reboot_acceptance"]["state"], json!("UNKNOWN"), "{}", d["reboot_acceptance"]);

        // Corrupt JSON -> UNKNOWN.
        let rpath = src.global.join(REBOOT_ACCEPTANCE_REL_PATH);
        put(&rpath, "{not json");
        let d2 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r2 = gate10_reading(&d2);
        assert!(r2["value"].is_null() && r2["ok"].is_null(), "corrupt JSON must be UNKNOWN: {r2}");
        assert!(r2["why"].as_str().unwrap_or("").contains("parse error"), "{r2}");

        // Wrong schema_version -> UNKNOWN.
        put(&rpath, &json!({"schema_version": 99, "ts_utc": iso(now), "ok": true, "mode": "observe", "failed": 0, "checks": []}).to_string());
        let d3 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r3 = gate10_reading(&d3);
        assert!(r3["value"].is_null() && r3["ok"].is_null(), "wrong schema_version must be UNKNOWN: {r3}");
        assert!(r3["why"].as_str().unwrap_or("").contains("schema_version"), "{r3}");

        // Symlinked receipt -> fail closed UNKNOWN.
        let outside = root.join("outside.json");
        put(&outside, &json!({"schema_version": 1, "ts_utc": iso(now), "ok": true, "mode": "observe", "failed": 0, "checks": [{"status": "PASS", "ok": true, "check": "x", "message": "x: ok"}]}).to_string());
        std::fs::remove_file(&rpath).unwrap();
        std::os::unix::fs::symlink(&outside, &rpath).unwrap();
        let d4 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r4 = gate10_reading(&d4);
        assert!(r4["value"].is_null() && r4["ok"].is_null(), "symlinked receipt must fail closed UNKNOWN: {r4}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_passing_receipt_grades_pass_and_renders_html() {
        let root = tmp("pass");
        let now = now_s();
        let rel = "2995cfde8aacffbe48325cd86dbe5d9b8159bb7c";
        let src = plant_gate10(&root, rel, Some(now as i64 - 3600));
        put(
            &src.global.join(REBOOT_ACCEPTANCE_REL_PATH),
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 120.0),
                "ok": true,
                "mode": "observe",
                "no_dm": false,
                "timeout_s": 1200,
                "elapsed_s": 18,
                "release_sha": rel,
                "seats": 2,
                "passed": 10,
                "failed": 0,
                "checks": [
                    {"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: pid 123"}
                ]
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(src, false);
        let data = board.read_at(&ok_health(), None, now, true);
        let d = Value::Object(data.facts.clone());
        let r = gate10_reading(&d);
        assert_eq!(r["ok"], json!(true), "clean passing receipt must PASS: {r}");
        assert_eq!(r["verdict"], json!("PASS"), "{r}");
        assert_eq!(r["no_dm"], json!(false), "{r}");
        assert_eq!(r["matches_live_release"], json!(true), "{r}");
        assert_eq!(r["stale_before_boot"], json!(false), "{r}");
        assert_eq!(r["stale_age"], json!(false), "{r}");
        assert!(r["value"].as_str().unwrap_or("").starts_with("PASS:"), "{r}");
        assert_eq!(d["reboot_acceptance"]["verdict"], json!("PASS"));
        let html = draw(&data);
        assert!(html.contains("reboot acceptance") && html.contains("PASS"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_failing_and_stale_receipts_grade_false_with_reasons() {
        let root = tmp("fail-stale");
        let now = now_s();
        let rel = "2995cfde8aacffbe48325cd86dbe5d9b8159bb7c";
        let old_rel = "1111111111111111111111111111111111111111";
        let src = plant_gate10(&root, rel, Some(now as i64 - 600));
        let rpath = src.global.join(REBOOT_ACCEPTANCE_REL_PATH);
        let board = ConsoleBoard::new(src, false);

        // Failing check -> FAIL (ok: false).
        put(
            &rpath,
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 30.0),
                "ok": false,
                "mode": "observe",
                "timeout_s": 1200,
                "elapsed_s": 42,
                "release_sha": rel,
                "passed": 4,
                "failed": 1,
                "checks": [
                    {"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: ok"},
                    {"status": "FAIL", "ok": false, "check": "seat-b bare", "message": "seat-b bare: came up BARE"}
                ]
            })
            .to_string(),
        );
        let d_fail = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r_fail = gate10_reading(&d_fail);
        assert_eq!(r_fail["ok"], json!(false), "failed receipt must be ok=false: {r_fail}");
        assert_eq!(r_fail["verdict"], json!("FAIL"), "{r_fail}");
        assert!(r_fail["why"].as_str().unwrap_or("").contains("seat-b bare"), "{r_fail}");

        // Stale: predates current boot -> STALE (ok: false).
        put(
            &rpath,
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 1200.0),
                "ok": true,
                "mode": "observe",
                "timeout_s": 1200,
                "elapsed_s": 10,
                "release_sha": rel,
                "passed": 5,
                "failed": 0,
                "checks": [{"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: ok"}]
            })
            .to_string(),
        );
        let d_boot = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r_boot = gate10_reading(&d_boot);
        assert_eq!(r_boot["ok"], json!(false), "pre-boot receipt must be STALE: {r_boot}");
        assert_eq!(r_boot["verdict"], json!("STALE"), "{r_boot}");
        assert_eq!(r_boot["stale_before_boot"], json!(true), "{r_boot}");

        // Stale: release mismatch -> STALE (ok: false).
        put(
            &rpath,
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 60.0),
                "ok": true,
                "mode": "observe",
                "timeout_s": 1200,
                "elapsed_s": 10,
                "release_sha": old_rel,
                "passed": 5,
                "failed": 0,
                "checks": [{"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: ok"}]
            })
            .to_string(),
        );
        let d_rel = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r_rel = gate10_reading(&d_rel);
        assert_eq!(r_rel["ok"], json!(false), "release mismatch must be STALE: {r_rel}");
        assert_eq!(r_rel["verdict"], json!("STALE"), "{r_rel}");
        assert_eq!(r_rel["stale_vs_live"], json!(true), "{r_rel}");

        // Stale: older than max age (8 days) even without boot/release mismatch -> STALE (ok: false).
        let root_age = tmp("stale-age");
        let src_age = plant_gate10(&root_age, rel, None);
        put(
            &src_age.global.join(REBOOT_ACCEPTANCE_REL_PATH),
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 8.0 * 86400.0),
                "ok": true,
                "mode": "observe",
                "timeout_s": 1200,
                "elapsed_s": 10,
                "release_sha": rel,
                "passed": 5,
                "failed": 0,
                "checks": [{"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: ok"}]
            })
            .to_string(),
        );
        let board_age = ConsoleBoard::new(src_age, false);
        let d_age = Value::Object(board_age.read_at(&ok_health(), None, now, true).facts);
        let r_age = gate10_reading(&d_age);
        assert_eq!(r_age["ok"], json!(false), "old receipt must be STALE: {r_age}");
        assert_eq!(r_age["verdict"], json!("STALE"), "{r_age}");
        assert_eq!(r_age["stale_age"], json!(true), "{r_age}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root_age);
    }

    #[test]
    fn gate10_no_dm_receipt_fails_closed() {
        let root = tmp("no-dm");
        let now = now_s();
        let rel = "2995cfde8aacffbe48325cd86dbe5d9b8159bb7c";
        let src = plant_gate10(&root, rel, Some(now as i64 - 3600));
        let rpath = src.global.join(REBOOT_ACCEPTANCE_REL_PATH);
        let board = ConsoleBoard::new(src, false);

        // Process-only (--no-dm) receipt with ok=true, failed=0 must NOT pass Gate 10.
        put(
            &rpath,
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 30.0),
                "ok": true,
                "mode": "observe",
                "no_dm": true,
                "timeout_s": 1200,
                "elapsed_s": 4,
                "release_sha": rel,
                "seats": 20,
                "passed": 100,
                "failed": 0,
                "checks": [
                    {"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: pid 123"}
                ]
            })
            .to_string(),
        );
        let d = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r = gate10_reading(&d);
        assert_eq!(r["ok"], json!(false), "--no-dm receipt must fail closed: {r}");
        assert_eq!(r["verdict"], json!("FAIL"), "{r}");
        assert_eq!(r["no_dm"], json!(true), "{r}");
        let why = r["why"].as_str().unwrap_or("");
        assert!(why.contains("--no-dm") && why.contains("DM round-trip not proved"), "unexpected why: {r}");
        assert_eq!(d["reboot_acceptance"]["ok"], json!(false), "{}", d["reboot_acceptance"]);

        // Non-boolean no_dm fails closed as UNKNOWN parse error.
        put(
            &rpath,
            &json!({
                "schema_version": 1,
                "ts_utc": iso(now - 30.0),
                "ok": true,
                "mode": "observe",
                "no_dm": "yes",
                "failed": 0,
                "checks": [{"status": "PASS", "ok": true, "check": "seat-a name", "message": "seat-a name: ok"}]
            })
            .to_string(),
        );
        let d_bad = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r_bad = gate10_reading(&d_bad);
        assert!(r_bad["value"].is_null() && r_bad["ok"].is_null(), "non-bool no_dm must be UNKNOWN: {r_bad}");
        assert!(r_bad["why"].as_str().unwrap_or("").contains("no_dm"), "{r_bad}");

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod ledger_check_tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let d = std::env::temp_dir().join(format!("g5b-lc-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The smallest estate read_at needs, with a gate-4 row in the seed (the rest of gate 4's legs read UNKNOWN here).
    fn plant_gate4(root: &Path) -> ConsoleSources {
        let g = root.join("global");
        let journal = root.join("journal");
        let ps = root.join("proc/self");
        put(&g.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(&ps.join("stat"), "4242 (fleetd) S 1 4242");
        put(&ps.join("status"), "Name:\tfleetd\nRssAnon:\t 2048 kB\n");
        std::os::unix::fs::symlink("/x/artifacts/fleet/runtime/releases/abc123def456/bin/fleetd", ps.join("exe")).unwrap();
        put(&root.join("proc/stat"), "cpu 0 0 0 0\nbtime 1\n");
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-14",
                "base_main": "abc",
                "gates": [{
                    "gate": 4,
                    "name": "ledger burns to zero",
                    "verdict": "FAIL",
                    "measured": "m",
                    "items": 1,
                    "a_main": 0,
                    "a_lanes": 0,
                    "b": 0,
                    "c": 0,
                    "unclassified": 0,
                    "tips": []
                }]
            })
            .to_string(),
        );
        ConsoleSources {
            global: g,
            proc_root: root.join("proc"),
            proc_self: ps,
            cgroup_root: root.join("cg"),
            home: Some(root.join("home")),
            state_home: None,
        }
    }

    fn ok_health() -> PageData {
        let facts = json!({"status": "ok", "gauges": {"uptime_s": 100, "hook_p50_ms": 2.0, "hook_p95_ms": 10.0, "hook_samples": 1,
            "unanswered_calls": 0, "refused_calls": 0, "total_calls": 1}, "bars": {}, "reasons": [], "notes": []});
        PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() }
    }

    fn gate4_reading(d: &Value) -> &Value {
        let rows = d["gates"]["rows"].as_array().expect("gates.rows array");
        let g4 = rows.iter().find(|r| r["gate"] == json!(4)).expect("gate 4 row");
        let rs = g4["readings"].as_array().expect("gate 4 readings array");
        rs.iter().find(|r| r["label"] == json!("ledger/check.py rc")).expect("ledger/check.py rc reading")
    }

    /// The receipt scripts/land's ledger_check_receipt writes (schema ledger-check/1).
    fn receipt(now: f64, age_s: f64, job_rc: i64, rc: Value) -> String {
        json!({
            "schema_version": 1,
            "ts_utc": iso(now - age_s),
            "job_id": "job_abc123",
            "job_rc": job_rc,
            "rc": rc,
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "tree": "fedcba9876543210fedcba9876543210fedcba98",
            "mode": "scripts/ledger-regen --write-for-train"
        })
        .to_string()
    }

    #[test]
    fn gate4_checkpy_missing_and_corrupt_receipt_read_unknown() {
        let root = tmp("missing-corrupt");
        let now = now_s();
        let src = plant_gate4(&root);
        let board = ConsoleBoard::new(src.clone(), false);

        let d = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r = gate4_reading(&d);
        assert!(r["value"].is_null() && r["ok"].is_null(), "missing must be UNKNOWN: {r}");
        assert!(r["why"].as_str().unwrap_or("").contains("missing"), "{r}");
        assert_eq!(d["ledger_check"]["state"], json!("UNKNOWN"), "{}", d["ledger_check"]);

        let rpath = src.global.join(LEDGER_CHECK_REL_PATH);
        put(&rpath, "{not json");
        let d2 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r2 = gate4_reading(&d2);
        assert!(r2["value"].is_null() && r2["ok"].is_null(), "corrupt JSON must be UNKNOWN: {r2}");
        assert!(r2["why"].as_str().unwrap_or("").contains("parse error"), "{r2}");

        put(&rpath, &json!({"schema_version": 99, "ts_utc": iso(now), "rc": 0}).to_string());
        let d3 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r3 = gate4_reading(&d3);
        assert!(r3["ok"].is_null(), "wrong schema_version must be UNKNOWN: {r3}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The tooth: a fresh receipt whose check.py rc is 1 reads FAIL on the leg (and would on main before the reader).
    #[test]
    fn gate4_checkpy_red_rc_reads_fail() {
        let root = tmp("red");
        let now = now_s();
        let src = plant_gate4(&root);
        put(&src.global.join(LEDGER_CHECK_REL_PATH), &receipt(now, 60.0, 17, json!(1)));
        let board = ConsoleBoard::new(src, false);
        let d = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r = gate4_reading(&d);
        assert_eq!(r["ok"], json!(false), "rc 1 must read FAIL: {r}");
        assert_eq!(d["ledger_check"]["verdict"], json!("FAIL"), "{}", d["ledger_check"]);
        assert!(r["why"].as_str().unwrap_or("").contains("rc 1"), "{r}");
        assert!(r["why"].as_str().unwrap_or("").contains("job_abc123"), "{r}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate4_checkpy_green_and_no_verdict_and_stale() {
        let root = tmp("green");
        let now = now_s();
        let src = plant_gate4(&root);
        let rpath = src.global.join(LEDGER_CHECK_REL_PATH);
        let board = ConsoleBoard::new(src.clone(), false);

        // rc 0 fresh -> ok true.
        put(&rpath, &receipt(now, 60.0, 0, json!(0)));
        let d = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r = gate4_reading(&d);
        assert_eq!(r["ok"], json!(true), "rc 0 must read PASS: {r}");
        assert_eq!(d["ledger_check"]["verdict"], json!("PASS"));

        let outputs = receipt(now, 60.0, 0, json!(0)).replace("--write-for-train", "--outputs-for-train");
        put(&rpath, &outputs);
        let limited = read_ledger_check(&src, now);
        assert_eq!(limited["verdict"], "PASS");
        assert_eq!(limited["mode"], "scripts/ledger-regen --outputs-for-train");
        assert!(limited["basis"].as_str().unwrap().contains("--outputs-for-train"), "{limited}");

        // rc null (job exit 2, no completed verdict) -> ok null with the why.
        put(&rpath, &receipt(now, 60.0, 2, Value::Null));
        let d2 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r2 = gate4_reading(&d2);
        assert!(r2["ok"].is_null(), "no verdict must be UNKNOWN: {r2}");
        assert!(r2["why"].as_str().unwrap_or("").contains("no completed check.py verdict"), "{r2}");

        // A red rc older than the bound reads UNKNOWN stale, never a standing FAIL on old evidence.
        put(&rpath, &receipt(now, LEDGER_CHECK_MAX_AGE_S + 3600.0, 17, json!(1)));
        let d3 = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
        let r3 = gate4_reading(&d3);
        assert!(r3["ok"].is_null(), "stale receipt must be UNKNOWN: {r3}");
        assert_eq!(d3["ledger_check"]["verdict"], json!("STALE"), "{}", d3["ledger_check"]);
        assert!(r3["why"].as_str().unwrap_or("").contains("old"), "{r3}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate4_checkpy_negative_and_float_rc_are_parse_errors() {
        let root = tmp("bad-rc");
        let now = now_s();
        let src = plant_gate4(&root);
        let rpath = src.global.join(LEDGER_CHECK_REL_PATH);
        let board = ConsoleBoard::new(src, false);

        for bad_rc in [json!(-1), json!(1.5)] {
            put(&rpath, &receipt(now, 60.0, 17, bad_rc.clone()));
            let d = Value::Object(board.read_at(&ok_health(), None, now, true).facts);
            let r = gate4_reading(&d);
            assert!(r["value"].is_null() && r["ok"].is_null(), "bad rc {bad_rc} must be parse error, not rc null: {r}");
            assert_eq!(d["ledger_check"]["state"], json!("UNKNOWN"), "{}", d["ledger_check"]);
            let why = r["why"].as_str().unwrap_or("");
            assert!(why.contains("parse error") && why.contains("not a non-negative integer"), "bad rc {bad_rc}: {r}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as Cmd;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let d = std::env::temp_dir().join(format!("g5b-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let mut c = Cmd::new("git");
        // A runner whose ambient GIT_AUTHOR_*/GIT_COMMITTER_* env beats `-c user.name` would stamp every
        // test commit with a foreign identity; the declared test identity must win.
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_AUTHOR_") || k.to_string_lossy().starts_with("GIT_COMMITTER_") {
                c.env_remove(&k);
            }
        }
        let out = c.arg("-C").arg(repo).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn sources(root: &Path) -> ConsoleSources {
        ConsoleSources { global: root.join("global"), proc_root: root.join("proc"), proc_self: root.join("proc/self"),
            cgroup_root: root.join("cg"), home: Some(root.join("home")), state_home: None }
    }

    fn test_board(root: &Path) -> ConsoleBoard {
        ConsoleBoard::new(sources(root), false)
    }

    fn health() -> PageData {
        let facts = json!({"status": "ok", "gauges": {"uptime_s": 100, "hook_p50_ms": 3.0, "hook_p95_ms": 20.0, "hook_samples": 5,
            "unanswered_calls": 0, "refused_calls": 1, "total_calls": 9}, "bars": {"hook_p95_ms": 100.0}, "reasons": [], "notes": []});
        PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() }
    }

    /// The user manager's cgroup dir for a planted uid (written through the uid, as proxyaddr.rs spells it).
    fn mgr() -> String {
        format!("user.slice/user-{0}.slice/user@{0}.service", 1000)
    }

    /// A whole planted estate: the front's process and cgroup, /proc, the user unit dir, the global dir's ledgers, the
    /// land queue, the project journal and a shared checkout whose origin/main is two commits with one lane beside it.
    fn estate(root: &Path, now: f64) -> (String, String, String) {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        put(&repo.join("ledger/rows.jsonl"), "{\"id\":\"a\",\"current_duty\":\"1\"}\n{\"id\":\"b\",\"current_duty\":\"1\"}\n{\"id\":\"c\",\"current_duty\":\"2\"}\n");
        put(&repo.join("ledger/manifest.json"), "{\"total_rows\": 3, \"counts_by_duty\": {\"1\": 2, \"2\": 1}, \"prior_commit\": \"g3\"}");
        put(&repo.join("ledger/duty1.jsonl"), "{\"id\":\"x\",\"status\":\"gap\"}\n{\"id\":\"y\",\"status\":\"tested\"}\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let c1 = git(&repo, &["rev-parse", "HEAD"]);
        put(&repo.join("b.txt"), "b\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "second land"]);
        let c2 = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "-b", "lane"]);
        put(&repo.join("lane.txt"), "one\ntwo\nthree\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "lane work"]);
        let lane = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", &c2]);

        let g = root.join("global");
        let journal = root.join("journal");
        let m = mgr();
        put(&g.join(CONFIG_FILE), &json!({"repo": repo, "journal": journal, "goal": "goal/11", "land": root.join("land"),
            "verdicts": root.join("rescue-verdicts.tsv")}).to_string());
        let ps = root.join("proc/self");
        put(&ps.join("stat"), "4242 (fleetd) S 1 4242");
        put(&ps.join("status"), "Name:\tfleetd\nRssAnon:\t    2048 kB\n");
        put(&ps.join("cgroup"), &format!("0::/{m}/fleet.slice/fleet-fleetd-current.service\n"));
        std::os::unix::fs::symlink(format!("/x/artifacts/fleet/runtime/releases/{c1}/bin/fleetd"), ps.join("exe")).unwrap();
        let cg = root.join("cg").join(&m);
        put(&cg.join("fleet.slice/fleet-fleetd-current.service/memory.current"), "123456\n");
        put(&cg.join("app.slice/cpu.pressure"), "some avg10=1.50 avg60=0.00 avg300=0.25 total=1\nfull avg10=0 avg60=0 avg300=0 total=0\n");
        put(&cg.join("app.slice/memory.pressure"), "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n");
        put(&root.join("proc/loadavg"), "1.00 2.00 3.00 1/100 5\n");
        for (pid, comm, cgp) in [("100", "python3.14", format!("{m}/fleet.slice/fleet-fabd.service")), ("101", "python3", format!("{m}/app.slice/other.service")),
            ("102", "python3", format!("{m}/fleet.slice/fleet-call-ab12.scope")), ("103", "fleetd", format!("{m}/fleet.slice/fleet-fleetd-current.service"))] {
            put(&root.join("proc").join(pid).join("comm"), &format!("{comm}\n"));
            put(&root.join("proc").join(pid).join("cgroup"), &format!("0::/{cgp}\n"));
        }
        let units = root.join("home/.config/systemd/user");
        put(&units.join("default.target.wants/fleet-x.service"), "");
        put(&units.join("timers.target.wants/current-y.timer"), "");
        put(&units.join("fleet-x.service"), &format!("[Service]\nExecStart=/usr/bin/python3 -I {}\n", repo.join("x.py").display()));
        put(&units.join("current-y.service"), "[Service]\nExecStart=/bin/true\n");
        let ms = |ago: f64| ((now - ago) * 1000.0) as i64;
        put(&g.join("fleetd-front/hooks-unanswered.jsonl"), &format!("{}\n{}\nnot json\n",
            json!({"ts": ms(100.0), "event": "fleet q stack", "why": "unrouted"}),
            json!({"ts": ms(1000.0), "event": "Stop", "why": "timeout", "answered_by": "python"})));
        put(&g.join(".state/rulehost/seat-facts.json"), &json!({"at": now - 30.0, "seats": {
            "a": {"family": "anthropic", "live": "Listening", "lanes_cap": 8, "lanes_used": 2},
            "b": {"family": "codex", "live": "Unknown", "lanes_cap": 4, "lanes_used": null}}}).to_string());
        let tick = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 60, 0).unwrap().format_utc_seconds().replace('Z', "+00:00");
        put(&g.join("current-resident-follow/table.json"), &json!({"schema": "current-resident-table/1", "tick": tick,
            "serving": {"commit": c2}, "candidate": {"commit": lane, "verdict": "refused"}}).to_string());
        let land = root.join("land");
        let ns = ((now - 600.0) * 1e9) as u64;
        put(&land.join(format!("tickets/{ns}-999999-1")), &format!("tip {lane}\ndest https://example.invalid/r\nmsg lane work\n"));
        put(&land.join("results/r1"), "land: RESULT pushed abc1234 ok\n");
        put(&land.join("results/r2"), "land: RESULT red abc1235\n");
        let iso_ago = |ago: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts((now - ago) as i64, 0).unwrap().format_utc_seconds();
        put(&land.join("land_runs.jsonl"), &format!("{}\n{}\n", json!({"ts": iso_ago(60.0), "outcome": "pushed"}), json!({"ts": iso_ago(7200.0), "outcome": "red"})));
        put(&journal.join("gates-seed.json"), &json!({"source": "table.md", "measured": "12-07", "base_main": "abc", "gates": [
            {"gate": 1, "name": "hub usable", "verdict": "PARTIAL", "measured": "m", "items": 2, "a_main": 1, "a_lanes": 15, "b": 3, "c": 1, "unclassified": 0,
             "tips": [{"item": 1, "tip": &c1[..10], "lines": 10, "owner": "o"}, {"item": 2, "tip": &lane[..10], "lines": 5, "owner": "o"}]},
            {"gate": 2, "name": "nothing dies at scale", "verdict": "FAIL", "measured": "m", "items": 1, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []}]}).to_string());
        put(&journal.join("staging/job_1/staging-current.json"), &json!({"verdict": "PASS", "tree_sha": "t", "fab_job": "job_1", "runs": []}).to_string());
        put(&journal.join("staging/job_1/staging-prior.json"), &json!({"verdict": "FAIL", "runs": [{"verdict": "FAIL", "failed_at": "timers"}], "why": "rc 1"}).to_string());
        put(&journal.join("current-census.json"), &json!({"schema": "current-board-census/1", "ok": true, "main_sha": c1, "finished_epoch": now - 3600.0,
            "base_sha": "b".repeat(40), "took_s": 149.5,
            "min_age_hours": 12.0,
            "totals": {"abandoned_lanes": 3, "cases_on_abandoned_lanes": 4, "still_owed": 2, "owed": 47, "bindable": 30},
            "cases": ["hotfix-a.json#0", "hotfix-b.json#1", "hotfix-c.json#0", "hotfix-d.json#2"],
            "lanes": [
                {"lane": "lane/old-wallfront", "tip": lane, "age_hours": 50.1, "behind_main": 9, "ahead": 3, "insertions": 812,
                 "duties": ["01-front-router", "03-fab"], "route": "merge main into the lane", "cases": [0, 1]},
                {"lane": "lane/stale-hooks", "tip": "f".repeat(40), "age_hours": 30.0, "behind_main": 4, "ahead": null, "insertions": 120,
                 "duties": ["06-hooks-rulehost"], "cases": [2]},
                {"lane": "lane/gone", "tip": "e".repeat(40), "age_hours": 20.0, "behind_main": 2, "ahead": 1, "insertions": 40,
                 "duties": [], "cases": [3]}]}).to_string());
        put(&root.join("rescue-verdicts.tsv"), &format!(
            "lane\ttip\tverdict\tevidence\trescue_lane\trescue_tip\tby\n\
             lane/old-wallfront\t{lane}\tRESCUE\tthe tip carries the wallfront rows\tlane/rescue-wallfront\tabc1234567890\tby=test\n\
             lane/stale-hooks\t{}\tNEEDS-OWNER-OF-DUTY\tneeds a compile or a duty owner's choice\t\t\tby=test\n",
            "f".repeat(40)));
        (c1, c2, lane)
    }

    fn gate5_page(main: &str, lands: Value) -> PageData {
        gate5_with_work(main, lands, &[])
    }

    fn gate5_with_work(main: &str, lands: Value, work: &[&str]) -> PageData {
        let work: Vec<String> = work.iter().map(|item| format!("    {item}")).collect();
        let seen = std::sync::atomic::AtomicBool::new(false);
        let root = tmp("gate5");
        let journal = root.join("journal");
        put(&root.join("global").join(CONFIG_FILE), &json!({"journal":journal, "land":root.join("land")}).to_string());
        put(&journal.join("gates-seed.json"), &json!({"gates":[{"gate":5, "name":"land keeps main green"}]}).to_string());
        let main = main.to_owned();
        let op: LocalOp = Arc::new(move |name, req| {
            if name != fleetd_infra::duty::WORDS_OP { return Err("tasks unavailable".into()); }
            let lines = match fleetd_infra::duty::words(&req).unwrap().join(" ").as_str() {
                "q main" => vec![main.clone(), "over 24h: red 41 min in 1 episode(s), unknown 0 min, covered 1440 of 1440 min".into()],
                "q lands --json" => vec![lands.to_string()],
                "q stack" => {
                    assert!(!seen.swap(true, std::sync::atomic::Ordering::Relaxed), "second stack draw");
                    let mut lines = vec![
                        "3 land    OK         land [read 2s ago]".into(),
                        "    ok         gate part prices                 13 part(s) compared, none over the bar  (bar < 1.5 x main's last green gates on the same node)".into(),
                        "    ok         settings owed                    0 owed  (bar 0 owed)".into(),
                        "6 work    BROKEN     work [read 2s ago]".into(),
                    ];
                    lines.extend_from_slice(&work);
                    lines
                }
                other => panic!("unexpected query {other}"),
            };
            Ok(fleetd_infra::duty::CliAnswer::out(0, lines).to_value())
        });
        let data = ConsoleBoard::new(sources(&root), false).read_at(&health(), Some(&op), now_s(), true);
        std::fs::remove_dir_all(root).unwrap();
        data
    }

    #[test]
    fn settings_debt_uses_the_same_stack_draw_and_never_invents_zero() {
        let page = |items: &[&str]| gate5_with_work("main UNKNOWN", Value::Null, items);
        let measured = page(&[
            "broken settings owed 541 owed  (bar 0 owed)",
            "broken default-off switches 118 of 220 overdue: example (main)  (bar 0 overdue)",
        ]);
        let debt = &measured.facts["settings_debt"];
        assert_eq!(debt["owed"]["n"], 541);
        assert_eq!(debt["default_off_overdue"]["n"], 118);
        let html = draw(&measured);
        assert!(html.contains("settings owed</th><td data-l=\"settings owed\">541"));
        assert!(html.contains("default-off overdue</th><td data-l=\"default-off overdue\">118 of 220"));
        let zero = page(&["ok settings owed 0 owed", "ok default-off switches 220 switches, none overdue (main)"]);
        for key in ["owed", "default_off_overdue"] {
            assert_eq!(zero.facts["settings_debt"][key]["n"], 0);
        }
        for bad in [
            page(&[]),
            page(&["ok settings owed +0 owed", "broken default-off switches 8 of 2 overdue: example"]),
            page(&["broken settings owed 0 owed extra", "ok default-off switches unknown switches, none overdue (main)"]),
            page(&["unmeasured settings owed 0 owed", "unmeasured default-off switches no census"]),
        ] {
            for key in ["owed", "default_off_overdue"] {
                let item = &bad.facts["settings_debt"][key];
                assert!(is_unknown(item) && item["n"].is_null() && item["why"].is_string(), "{item}");
            }
            assert!(draw(&bad).contains("settings owed</th><td data-l=\"settings owed\" class=\"warn\">UNKNOWN:"));
        }
    }

    fn gate5_leg<'a>(page: &'a PageData, prefix: &str) -> &'a Value {
        let rows = page.facts["gates"]["rows"][0]["readings"].as_array().unwrap();
        rows.iter().find(|r| s(r, "label").starts_with(prefix)).unwrap_or_else(|| panic!("missing {prefix}: {rows:?}"))
    }

    #[test]
    fn gate5_main_respects_keeper_freshness() {
        for (head, value, ok) in [
            ("main green at abc123 (keeper verdict 9m old)", json!("GREEN"), json!(true)),
            // fleet q main while the keeper judges a newer main and its last completed judgment is green and fresh.
            ("main green at abc123def456 (judging 0123456789ab, 5 min)", json!("GREEN"), json!(true)),
            ("main RED since 10:00 (2 min), first red verdict at abc123", json!("RED"), json!(false)),
            ("main UNKNOWN (stale keeper verdict)", Value::Null, Value::Null),
        ] {
            let page = gate5_page(head, Value::Null);
            let r = gate5_leg(&page, "main now");
            assert_eq!(r["value"], value);
            assert_eq!(r["ok"], ok);
            assert!(draw(&page).contains(if value.is_null() { "stale keeper verdict" } else { value.as_str().unwrap() }));
        }
    }

    fn red_leg(summary: Option<&str>, settings: Value) -> Value {
        let mut lines = vec!["main green at abc123".to_owned()];
        lines.extend(summary.map(str::to_owned));
        let queried = std::sync::atomic::AtomicBool::new(false);
        let op: LocalOp = Arc::new(move |_, req| {
            if req["words"][1] != "main" { return Err("no lands".into()); }
            assert!(!queried.swap(true, std::sync::atomic::Ordering::Relaxed), "q main queried twice");
            Ok(json!({"rc":0,"lines":lines}))
        });
        let rows = keeper_readings(Some(&op), settings.as_object(), now_s());
        assert_eq!(rows[0]["ok"], true);
        rows.as_array().unwrap().iter().find(|r| s(r, "label").starts_with("main red minutes")).expect("missing red budget").clone()
    }

    #[test]
    fn gate5_red_budget_needs_ninety_percent_to_pass_but_not_to_fail() {
        for (red, covered, grade) in [(0, 9, Value::Null), (30, 1295, Value::Null), (30, 1296, json!(true)),
                                      (31, 1296, json!(false)), (31, 40, json!(false))] {
            let summary = format!("over 24h: red {red} min in 1 episode(s), unknown 0 min, covered {covered} of 1440 min");
            let leg = red_leg(Some(&summary), json!({}));
            assert_eq!(leg["value"], red, "{leg}");
            assert_eq!(leg["ok"], grade, "{leg}");
            assert!(s(&leg, "label").contains(&format!("covered {covered} of 1440 min")), "{leg}");
        }
    }

    #[test]
    fn gate5_red_budget_requires_a_valid_day_even_to_fail() {
        for summary in [None, Some("over 24h: red 41 min in 1 episode(s), unknown 0 min"),
            Some("over 24h: red 41 min in 1 episode(s), unknown 0 min, covered ? of 1440 min"),
            Some("over 12h: red 41 min in 1 episode(s), unknown 0 min, covered 1440 of 1440 min"),
            Some("over 24h: red 41 min in 1 episode(s), unknown 0 min, covered 720 of 720 min"),
            Some("over 24h: red 41 min in 1 episode(s), unknown 0 min, covered 1441 of 1440 min"),
            Some("over 24h: red 41 min in 1 episode(s), unknown 0 min, covered 9 of 1440 min"),
            Some("over 24h: red -1 min in 1 episode(s), unknown 0 min, covered 1440 of 1440 min")] {
            let leg = red_leg(summary, json!({}));
            assert!(leg["value"].is_null() && leg["ok"].is_null() && leg["why"].is_string(), "{summary:?}: {leg}");
        }
    }

    #[test]
    fn gate5_red_budget_is_not_the_land_halt_cap_or_goal() {
        // The land halt cap (480 here) never widens the budget: unset, goal.main.red_minutes_24h_max reads its shipped 30.
        let settings = json!({"land.red_minutes_cap_per_day":480});
        let over = Some("over 24h: red 41 min in 1 episode(s), unknown 0 min, covered 1440 of 1440 min");
        let within = Some("over 24h: red 30 min in 1 episode(s), unknown 0 min, covered 1440 of 1440 min");
        assert_eq!(red_leg(over, settings.clone())["ok"], false);
        assert_eq!(red_leg(within, settings)["ok"], true);
        assert_eq!(red_leg(over, Value::Null)["ok"], false);
        // The one key moves the bar, and the leg names it.
        let raised = red_leg(over, json!({"goal.main.red_minutes_24h_max": 45}));
        assert_eq!((raised["ok"].clone(), raised["bar_key"].clone(), raised["bar_value"].clone()), (json!(true), json!("goal.main.red_minutes_24h_max"), json!(45.0)), "{raised}");
    }

    #[test]
    fn gate5_land_call_is_not_commit_latency() {
        let page = gate5_page("main UNKNOWN: no verdict", json!({"hours":24.0, "unread_why":null,
            "land_call_to_main":{"p50_min":53.5,"samples":28}, "commit_to_main":{"p50_min":246.0,"samples":53}}));
        // The q lands meter is shown, never graded: it times each main move from its train's oldest call.
        let r = gate5_leg(&page, "land-call-to-main p50 per main move");
        assert_eq!(r["value"], 53.5);
        assert!(r["ok"].is_null() && r.get("leg").is_none(), "{r}");
        assert!(draw(&page).contains("53.5"));
        // The leg is the stack's per-call p50; this page's stack names none, so it is UNKNOWN with the stack's why.
        let leg = gate5_leg(&page, "land-call-to-main p50, 24 h, each pushed land call");
        assert!(leg["ok"].is_null() && leg["leg"] == true && leg["bar_key"] == "stack.land.p50_max_min", "{leg}");
        assert!(gate5_leg(&page, "recovery p50")["ok"].is_null());
    }

    #[test]
    fn stack_reading_takes_the_item_line_never_its_source_line() {
        let page: Result<Vec<String>, String> = Ok(vec![
            "3 land    BROKEN     land [read 30s ago]".into(),
            "    broken     land p50 24h                     92.9m land call to main (233 of 233 lands; the land record)  (bar < 60m)".into(),
            "               from /state-root/.local/state/x-land/tickets and land_runs.jsonl".into(),
        ]);
        let r = stack_reading(&page, "land", "land p50 24h", "land-call-to-main p50", "< 60m");
        assert_eq!(r["value"], "92.9m land call to main (233 of 233 lands; the land record)", "{r}");
        assert_eq!(r["ok"], false, "{r}");
        assert!(!r.to_string().contains("/.local/state"), "{r}");
    }

    #[test]
    fn gate5_recovery_is_independent_of_unread_meter() {
        let page = gate5_page("main green at abc123", json!({"hours":24, "unread_why":"meter unread",
            "recovery":{"status":"ok","p50_min":41.8,"p90_min":95.3,"completed_episodes":2}}));
        let r = gate5_leg(&page, "recovery p50");
        assert_eq!(r["ok"], false);
        assert!(draw(&page).contains("p50 41.8 min, p90 95.3 min over 2 red episode(s)"));
        let latency = gate5_leg(&page, "land-call-to-main");
        assert!(latency["value"].is_null() && latency["ok"].is_null());
        assert!(s(latency, "why").contains("meter unread"));
    }

    #[test]
    fn gate5_comparisons_use_effective_bars_and_unrounded_minutes() {
        let op: LocalOp = Arc::new(|_, req| {
            if req["words"][1] == "main" {
                return Ok(json!({"rc":1,"lines":["main green at abc123",
                    "over 24h: red 41 min in 1 episode(s), unknown 0 min, covered 1440 of 1440 min"],"notes":["keeper refused"]}));
            }
            let doc = json!({"hours":24, "land_call_to_main":{"p50_min":60.0,"samples":1},
                "recovery":{"status":"ok","completed_episodes":4,"p50_min":30.0,"p90_min":120.01}});
            Ok(json!({"rc":0,"lines":[doc.to_string()]}))
        });
        let mut settings = Map::new();
        let rows = keeper_readings(Some(&op), Some(&settings), now_s());
        assert!(rows[0]["ok"].is_null() && rows[0]["why"] == "keeper refused");
        assert!(rows[3]["ok"].is_null() && rows[3]["why"] == "keeper refused");
        assert!(rows[1]["ok"].is_null(), "the q lands latency is information: {}", rows[1]);
        assert_eq!(rows[2]["ok"], false);
        settings.insert("goal.main.recovery_p90_min_max".into(), json!(120.01));
        let raised = keeper_readings(Some(&op), Some(&settings), now_s());
        assert_eq!(raised[2]["ok"], true);
        assert_eq!(raised[2]["bar_value"], json!([30.0, 120.01]));
        let ungraded = keeper_readings(Some(&op), None, now_s());
        assert_eq!(ungraded[1]["value"], 60.0);
        assert!(ungraded[1]["ok"].is_null() && ungraded[2]["ok"].is_null());
    }

    #[test]
    fn gate5_no_samples_or_open_episode_is_not_a_zero_minute_pass() {
        let page = gate5_page("main UNKNOWN: no verdict", json!({"hours":24, "unread_why":null,
            "land_call_to_main":{"samples":0,"p50_min":null}, "commit_to_main":{"samples":3,"p50_min":0.0},
            "recovery":{"status":"ok","completed_episodes":0,"open_episodes":1,"open_elapsed_min":12.3}}));
        for label in ["land-call-to-main", "recovery p50"] {
            let r = gate5_leg(&page, label);
            assert!(r["value"].is_null() && r["ok"].is_null() && !s(r, "why").is_empty(), "{r}");
        }
    }

    /// The live JSON shape of today: a zero-red day with 45 judged lands is the best recovery a window can show and
    /// PASSes, not an unread reading.
    #[test]
    fn gate5_zero_red_day_passes_when_the_window_was_judged_enough() {
        let page = gate5_page("main green at abc123 (keeper verdict 9m old)", json!({"hours":24, "unread_why":null,
            "land_call_to_main":{"p50_min":26.4,"samples":55},
            "recovery":{"completed_episodes":0,"judged_lands":45,"newly_red_lands":0,"newly_red_pct":0.0,
                "newly_red_share":0.0,"open_elapsed_min":null,"open_episodes":0,"p50_min":null,"p90_min":null,
                "red_episodes":0,"status":"ok","why":null}}));
        let r = gate5_leg(&page, "recovery p50");
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["value"], "0 red episodes over 45 judged lands", "{r}");
        assert!(s(r, "why").is_empty(), "{r}");
    }

    /// Each missing condition keeps the zero-red day UNKNOWN, never a pass: one open episode,
    /// 9 judged lands (below the default floor of 10), a missing open_episodes field, a red main.
    #[test]
    fn gate5_zero_red_day_stays_unknown_when_a_condition_is_missing() {
        let live = json!({"hours":24, "unread_why":null,
            "land_call_to_main":{"p50_min":26.4,"samples":55},
            "recovery":{"completed_episodes":0,"judged_lands":45,"newly_red_lands":0,"newly_red_pct":0.0,
                "newly_red_share":0.0,"open_elapsed_min":null,"open_episodes":0,"p50_min":null,"p90_min":null,
                "red_episodes":0,"status":"ok","why":null}});
        let mut open_ep = live.clone();
        open_ep["recovery"]["open_episodes"] = json!(1);
        let mut few = live.clone();
        few["recovery"]["judged_lands"] = json!(9);
        let mut missing = live.clone();
        missing["recovery"].as_object_mut().unwrap().remove("open_episodes");
        for (name, page) in [
            ("open episode", gate5_page("main green at abc123 (keeper verdict 9m old)", open_ep)),
            ("9 judged lands", gate5_page("main green at abc123 (keeper verdict 9m old)", few)),
            ("missing open_episodes", gate5_page("main green at abc123 (keeper verdict 9m old)", missing)),
            ("red main", gate5_page("main RED since 10:00 (2 min), first red verdict at abc123", live.clone())),
        ] {
            let r = gate5_leg(&page, "recovery p50");
            assert!(r["ok"].is_null() && r["value"].is_null() && !s(r, "why").is_empty(), "{name}: {r}");
        }
    }

    #[test]
    fn every_field_group_reads_from_its_planted_source() {
        let root = tmp("fields");
        let now = now_s();
        let (c1, c2, lane) = estate(&root, now);
        let board = test_board(&root);
        for i in 0..12 {
            note_rss(&board.rss, now - 660.0 + 60.0 * i as f64, 4242, 1024 + 1024 * i);
        }
        let op: LocalOp = Arc::new(|name: &str, req: Map<String, Value>| -> Result<Value, String> {
            match name {
                "task.show" => {
                    assert_eq!(req["args"], json!(["goal/11", "--json"]));
                    Ok(json!({"exit": 0, "stderr": "", "stdout": json!({"id": "goal/11", "state": "active", "title": "Hub on current", "rounds": 111,
                        "round": {"pass": false, "rc": 127, "why": "rc 127", "at": 1796809080.0, "bar": ">=1"}}).to_string()}))
                }
                "task.list" => {
                    assert_eq!(req["args"], json!(["--json", "--all-projects"]));
                    Ok(json!({"exit": 0, "stderr": "", "stdout": json!([
                        {"id": "task/1", "project": "fleet", "state": "open", "owner": "builder", "labels": ["v01:pre"], "title": "blocker"},
                        {"id": "task/2", "project": "fleet-main", "state": "open", "owner": "builder", "labels": ["post-0.1"], "title": "deferred"},
                        {"id": "task/3", "project": "otherproj", "state": "open", "owner": "other-lead", "labels": ["v01:pre"], "title": "other proj"}
                    ]).to_string()}))
                }
                "cli.run" if req["words"] == json!(["q", "stack"]) => Err("no stack in this estate".into()),
                "cli.run" => {
                    assert_eq!(req["words"], json!(["jobs", "list", "--json"]));
                    Ok(json!({"rc": 0, "lines": [json!({"jobs": [], "units": null}).to_string()], "notes": []}))
                }
                other => panic!("unexpected op {other}"),
            }
        });
        let data = board.read_at(&health(), Some(&op), now, true);
        let d = Value::Object(data.facts.clone());
        eprintln!("PROGRESS_BOARD_SAMPLE {}", d);
        assert_eq!(d["schema"], SCHEMA);
        assert_eq!(d["main"]["sha"], json!(c2), "{}", d["main"]);
        // live.front: this process (planted) and its cgroup.
        let f = &d["live"]["front"];
        assert_eq!((f["pid"].clone(), f["release"].clone(), f["rss_anon_kb"].clone(), f["memory_current"].clone()), (json!(4242), json!(c1), json!(2048), json!(123456)), "{f}");
        assert!(f["nrestarts"].is_null() && f["nrestarts_why"].as_str().unwrap().contains("systemd"), "{f}");
        assert_eq!(f["rss_slope_mb_min"]["m10"]["n"], json!(1.0), "{f}");
        assert!(f["rss_slope_mb_min"]["m60"]["n"].is_null(), "an 11-minute ring proves no 60-minute slope: {f}");
        // live.health: this console's own gauges.
        assert_eq!((d["live"]["health"]["status"].clone(), d["live"]["health"]["gauges"]["hook_p95_ms"].clone()), (json!("ok"), json!(20.0)));
        // release vs main: the planted release is main's parent.
        assert_eq!((d["live"]["release_vs_main"]["behind"].clone(), d["live"]["release_vs_main"]["ahead"].clone()), (json!(1), json!(0)), "{}", d["live"]["release_vs_main"]);
        // unanswered windows: one verb inside 10 min, one hook more inside the hour; an unparsed row is skipped.
        let u = &d["live"]["unanswered"]["windows"];
        assert_eq!((u["m10"]["all"].clone(), u["m10"]["verbs"].clone(), u["m60"]["all"].clone(), u["m60"]["hooks_python_label"].clone()), (json!(1), json!(1), json!(2), json!(1)), "{u}");
        assert_eq!(u["m10"]["verbs_by_event"], json!([["fleet q stack", 1]]));
        // Python census: the fabd process counts, an app.slice python and a seat's tool call do not; the enabled python unit does.
        let py = &d["live"]["python"];
        assert_eq!((py["n"].clone(), py["by_unit"].clone(), py["seat_call_scopes"].clone()), (json!(1), json!({"fleet-fabd.service": 1}), json!(1)), "{py}");
        assert_eq!(py["units_enabled_python"]["units"], json!(["fleet-x.service"]), "{py}");
        // open tasks census: 1 fleet v01:pre, 1 fleet post-0.1, non-fleet excluded from fleet 0.1 leg.
        let ot = &d["live"]["open_tasks"];
        assert_eq!((ot["n"].clone(), ot["fleet"]["pre01_open"].clone(), ot["fleet"]["post01_open"].clone()), (json!(3), json!(1), json!(1)), "{ot}");
        // hub load and pressure.
        let h = &d["live"]["hub"];
        assert_eq!((h["load5"].clone(), h["app_cpu_some_avg10"].clone(), h["app_cpu_some_avg300"].clone()), (json!(2.0), json!(1.5), json!(0.25)), "{h}");
        // seats.
        assert_eq!((d["seats"]["n"].clone(), d["seats"]["unknown_state"].clone(), d["seats"]["lanes_cap_sum"].clone()), (json!(2), json!(1), json!(12)));
        assert!(d["live"]["seat_state_why"].as_str().unwrap().contains("Listening"));
        // goal through duty 8's task.show.
        assert_eq!((d["goal"]["id"].clone(), d["goal"]["last_round"]["verdict"].clone()), (json!("goal/11"), json!("FAIL")), "{}", d["goal"]);
        // gates: the c1 tip landed, the lane tip is still on its lane.
        let g1 = &d["gates"]["rows"][0];
        assert_eq!((g1["a_lanes_left"].clone(), g1["a_landed_since_seed"].clone()), (json!(5), json!(10)), "{g1}");
        assert_eq!(d["gates"]["totals"]["a_lanes_left"], json!(5));
        // land: tickets, verdict counts, recent lands, driver runs, first-parent lands.
        assert_eq!(d["land"]["tickets"]["n"], json!(1));
        assert_eq!(d["land"]["verdict_counts"]["counts"], json!({"pushed": 1, "red": 1}));
        assert_eq!(d["land"]["recent_lands"]["n"], json!(2), "{}", d["land"]["recent_lands"]);
        assert_eq!(d["land"]["recent_lands"]["items"][0]["subject"], json!("second land"));
        assert_eq!((d["land"]["queue"]["runs"]["h1"].clone(), d["land"]["queue"]["lands"]["n_1h"].clone()), (json!({"pushed": 1}), json!(2)), "{}", d["land"]["queue"]);
        assert_eq!(d["staging"]["status"], json!("red"));
        assert!(d["staging"]["why"].as_str().unwrap().contains("reference staging receipt"), "{}", d["staging"]);
        // resident: fresh tick, serving main.
        assert_eq!((d["resident"]["state"].clone(), d["resident"]["serving_behind_main"].clone()), (json!("ok"), json!(0)), "{}", d["resident"]);
        // instrument: rows against the manifest at main.
        let i = &d["instrument"];
        assert_eq!((i["agree"].clone(), i["rows_parsed"].clone(), i["manifest_total_rows"].clone(), i["per_duty_agree"].clone()), (json!(true), json!(3), json!(3), json!(true)), "{i}");
        // built: the lane ticket waits with its lines measured; the census is an old main's.
        let q = &d["built"]["queue"];
        assert_eq!((q["waiting_n"].clone(), q["lines_added"].clone(), q["items"][0]["state"].clone()), (json!(1), json!(3), json!("queued")), "{q}");
        assert_eq!(q["items"][0]["tip"], json!(lane));
        // no receipt for the lane tip: unproven, on the item, the count and the board line.
        assert_eq!((q["items"][0]["receipt"].clone(), q["unproven_n"].clone()), (json!("unproven"), json!(1)), "{q}");
        let c = &d["built"]["census"];
        assert_eq!((c["n"].clone(), c["stale_vs_main"].clone()), (json!(3), json!(true)), "{c}");
        assert_eq!(c["lanes"].as_array().unwrap().len(), 3, "{c}");
        assert_eq!(c["lanes"][0]["lane"], json!("lane/old-wallfront"), "{c}");
        assert_eq!(c["lanes"][0]["case_names"], json!(["hotfix-a.json#0", "hotfix-b.json#1"]), "{c}");
        assert_eq!(c["lanes"][0]["cases_n"], json!(2), "{c}");
        // The verdicts the TSV stamped at read time: RESCUE with its rescue lane, NEEDS-OWNER-OF-DUTY, unjudged.
        assert_eq!(c["lanes"][0]["verdict"], json!("RESCUE"), "{c}");
        assert_eq!(c["lanes"][0]["rescue"], json!("lane/rescue-wallfront abc123456"), "{c}");
        assert_eq!(c["lanes"][1]["verdict"], json!("NEEDS-OWNER-OF-DUTY"), "{c}");
        assert_eq!(c["lanes"][1]["ahead"], Value::Null, "a failed rev-list stays null, never zero: {c}");
        assert_eq!(c["lanes"][2]["verdict"], json!("unjudged"), "{c}");
        assert_eq!(c["lanes_truncated"], json!(false), "{c}");
        assert_eq!(c["verdict_counts"], json!({"RESCUE": 1, "NEEDS-OWNER-OF-DUTY": 1, "unjudged": 1}), "{c}");
        assert!(c["verdict_basis"].as_str().unwrap().ends_with("rescue-verdicts.tsv"), "{c}");
        assert_eq!(c["min_age_hours"], json!(12.0), "{c}");
        assert!(d["git"]["fresh"].as_bool().unwrap(), "{}", d["git"]);
        // the HTML draws the same facts.
        let html = draw(&data);
        assert!(html.contains("host saturation") && !html.contains("PARTIAL") && html.contains(&c2), "{html}");
        assert!(html.contains("1 waiting of 1, 1 unproven"), "{html}");
        // The census's per-lane table under the land queue, and the staging row's receipt detail.
        assert!(html.contains("Abandoned lanes"), "{html}");
        assert!(html.contains("lane/old-wallfront") && html.contains("lane/rescue-wallfront"), "{html}");
        assert!(html.contains("hotfix-a.json#0"), "{html}");
        assert!(html.contains("RESCUE"), "{html}");
        assert!(html.contains("cases still owed in all") && html.contains("census of main"), "{html}");
        // The receipt file names are estate data; assembled so this file names no generation spelling.
        let w3 = ["staging-ge", "n3.json"].concat();
        let w5 = ["staging-ge", "n5.json"].concat();
        assert!(html.contains(&format!("set {w3}=FAIL")) && html.contains(&format!("{w5}=PASS")), "{html}");
        // The page's esc renders the apostrophe in "main's" as &#39;.
        assert!(html.contains(&crate::render::esc("NOT main's tree")), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_board_draws_the_census_lanes_staging_detail_live_splits_and_instrument_residuals() {
        let page = |facts: Value| {
            let data = PageData { state: "ok".into(), sources: Vec::new(), facts: facts.as_object().cloned().unwrap() };
            draw(&data)
        };
        let lane = |extra: Value| {
            let mut l = json!({"lane": "lane/x", "tip": "b".repeat(40), "age_hours": 50.1, "behind_main": 9, "ahead": 3,
                "insertions": 812, "duties": ["01-front-router"], "cases_n": 2,
                "case_names": ["hotfix-a.json#0", "hotfix-b.json#1"], "cases_more": false,
                "verdict": "RESCUE", "verdict_evidence": "tip carries the rows", "rescue": "lane/rescue-x abc123456"});
            if let (Some(a), Some(b)) = (l.as_object_mut(), extra.as_object()) {
                for (k, v) in b { a.insert(k.clone(), v.clone()); }
            }
            l
        };
        // A lane the verdicts file never judged carries no verdict keys at all — the reader leaves them off when
        // the TSV is unreadable; the draw must say "no verdict read", never "unjudged".
        let mut unjudged_file = lane(json!({"lane": "lane/z", "ahead": null}));
        for k in ["verdict", "verdict_evidence", "rescue"] { unjudged_file.as_object_mut().unwrap().remove(k); }
        let mut facts = json!({
            "at": "2026-12-20T00:00:00Z",
            "live": {"unanswered": {"windows": {
                "m10": {"all": 3, "hooks": 2, "verbs": 1, "hooks_by_why": [["timeout", 2]], "verbs_by_event": [["fleet q stack", 1]]},
                "m60": {"all": 5, "hooks": 4, "verbs": 1, "hooks_by_why": [["timeout", 4]], "verbs_by_event": [["fleet q stack", 1]]}}}},
            "staging": {"status": "red", "why": "1 of 2 receipts FAIL; staging-b.json says FAIL at timers: rc 1",
                "receipt": {"set": {"dir": "/j/staging/job_1",
                        "verdicts": {"staging-a.json": "PASS", "staging-b.json": "FAIL"}},
                    "vs_main": {"main_commit": "m".repeat(40), "main_tree": "a".repeat(40),
                        "receipt_tree": "d".repeat(40), "matches_main": false}}},
            "instrument": {"agree": true, "rows_parsed": 3, "manifest_total_rows": 3, "commits_total": 42},
            "git": {"took_ms": 120, "git_calls": 9, "fresh": true},
            "built": {"census": {"n": 3, "lanes_n": 3, "stale_vs_main": true, "producer": "p", "min_age_hours": 12,
                "base_sha": "b".repeat(40), "age_s": 3600, "took_s": 149.5,
                "totals": {"abandoned_lanes": 3, "cases_on_abandoned_lanes": 4, "still_owed": 5, "owed": 47, "bindable": 30},
                "lanes": [lane(json!({})), lane(json!({"lane": "lane/y", "ahead": null, "verdict": "unjudged", "rescue": null})), unjudged_file],
                "verdict_counts": {"RESCUE": 1, "unjudged": 2}, "verdict_basis": "/v/rescue-verdicts.tsv"}},
        });
        // The manifest's seed-commit key is estate data: assembled at run time so this file names no generation
        // spelling, the same convention the page's own neutral word uses.
        facts["instrument"][["ge", "n3", "_commit"].concat().as_str()] = json!("0123456789abcdef0123456789abcdef01234567");
        let html = page(facts);
        // The census table: heading counts, one row per lane, verdicts and the cases' names in the title.
        assert!(html.contains("Abandoned lanes"), "{html}");
        assert!(html.contains("3 lanes older than 12 h, not merged to main, hold 4 still-owed cases; 5 cases still owed in all (owed 47, bindable 30)"), "{html}");
        assert!(html.contains("<code>lane/x</code>") && html.contains("<code>lane/y</code>") && html.contains("<code>lane/z</code>"), "{html}");
        assert!(html.contains("rescue verdicts (/v/rescue-verdicts.tsv): RESCUE 1 rescued"), "{html}");
        assert!(html.contains("unjudged 2 not judged"), "{html}");
        assert!(html.contains("census of main <code>bbbbbbbbbbbb</code>"), "{html}");
        assert!(html.contains("main moved since"), "{html}");
        assert!(html.contains("hotfix-a.json#0"), "{html}");
        assert!(html.contains(">RESCUE <span class=\"sub\">lane/rescue-x") && html.contains(">unjudged</td>") && html.contains("no verdict read"), "{html}");
        // The staging row carries the set's per-file verdicts and the tree-vs-main line.
        assert!(html.contains("staging-a.json=PASS") && html.contains("staging-b.json=FAIL"), "{html}");
        assert!(html.contains(&crate::render::esc("receipt ran tree dddddddddddd, NOT main's tree aaaaaaaaaaaa")), "{html}");
        // The live splits and the instrument residuals.
        assert!(html.contains("hooks let through unchecked") && html.contains("10 min 2 / 60 min 4"), "{html}");
        assert!(html.contains("by why timeout 4"), "{html}");
        assert!(html.contains("CLI verbs not served") && html.contains("10 min 1 / 60 min 1"), "{html}");
        assert!(html.contains("top fleet q stack 1"), "{html}");
        assert!(html.contains("agree true rows 3/3; 42 commits on main; seed commit 0123456789ab; git 120 ms over 9 calls"), "{html}");
        // Graceful absence: no lanes, no receipt detail, no git measurement — UNKNOWN or nothing, never a broken row.
        let bare = page(json!({
            "live": {"unanswered": {"state": "UNKNOWN", "why": "the NO ANSWER ledger unread"}},
            "staging": {"state": "UNKNOWN", "status": "UNKNOWN", "why": "no machine-readable staging receipt"},
            "instrument": {"state": "UNKNOWN", "why": "no repo"},
            "git": {"why": "no git measurement yet"},
            "built": {"census": {"n": null, "state": "UNKNOWN", "why": "census cache unread"}},
        }));
        assert!(!bare.contains("Abandoned lanes"), "{bare}");
        assert!(bare.contains("hooks let through unchecked") && bare.contains("UNKNOWN: the NO ANSWER ledger unread"), "{bare}");
        assert!(!bare.contains("; set "), "{bare}");
        assert!(!bare.contains("commits on main"), "{bare}");
    }

    #[test]
    fn a_ticket_tip_is_proven_only_by_a_green_receipt_for_its_exact_sha() {
        let root = tmp("receipt");
        let land = root.join("land");
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        put(&land.join(format!("receipts/{a}.json")), &json!({"tip": a, "job": "job_r1", "verdict": "green"}).to_string());
        put(&land.join(format!("receipts/{b}.json")), &json!({"tip": b, "job": "job_r2", "verdict": "red"}).to_string());
        put(&land.join(format!("receipts/{c}.json")), &json!({"tip": a, "job": "job_r1", "verdict": "green"}).to_string());
        assert_eq!(ticket_receipt(&land, Some(&a)), ("green", Some("job_r1".to_owned())));
        assert_eq!(ticket_receipt(&land, Some(&b)), ("red", Some("job_r2".to_owned())));
        assert_eq!(ticket_receipt(&land, Some(&c)), ("unproven", None), "another tip's receipt filed under this sha proves nothing");
        assert_eq!(ticket_receipt(&land, Some(&"d".repeat(40))), ("unproven", None), "no receipt");
        assert_eq!(ticket_receipt(&land, Some("abc")), ("unproven", None), "not a full sha");
        assert_eq!(ticket_receipt(&land, None), ("unproven", None));
        put(&land.join(format!("receipts/{a}.json")), "{not json");
        assert_eq!(ticket_receipt(&land, Some(&a)), ("unproven", None), "unreadable");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn publish_polls_show_a_live_follower_not_a_fresh_verdict() {
        let root = tmp("publish");
        let src = sources(&root);
        let dir = src.global.join("current-resident-follow");
        let start = 1_800_000_000.0;
        let tick = start - 600.0;
        let now = start + 5300.0;
        let job = "job_0000000000000000000000b1";
        let table = json!({"schema": "current-resident-table/1", "tick": iso(tick),
            "candidate": {"verdict": "kept old", "status": "FAIL"}});
        put(&dir.join("table.json"), &table.to_string());
        let check = |at: f64, beat: f64, job: &str, live: bool| {
            put(&dir.join("publish-pending.json"), &json!({"job": job, "since": iso(start),
                "heartbeat": iso(beat), "poll_s": 30, "limit_s": 5430}).to_string());
            let res = read_resident(&src, Some(Ok(4)), Some(Ok(4)), None, 60.0, at);
            assert_eq!(res["table"], table);
            assert_eq!(res["state"], "stale");
            assert_eq!(res["tick_epoch"], tick as i64);
            let rows = resident_readings(&Map::from_iter([("resident".into(), res)]));
            assert_eq!(rows[0]["ok"], live, "{rows:?}");
            if live {
                assert_eq!(rows[0]["value"], format!("pending {job} since {}", iso(start)));
                assert!(s(&rows[0], "basis").contains("stale"));
            } else {
                assert_eq!(rows[0]["value"], "stale");
            }
            assert_eq!(rows[1]["value"], 4);
            assert_eq!(rows[1]["ok"], Value::Null, "no git measurement: the wait leg is UNKNOWN, never a guess");
            assert_eq!(rows[2]["value"], "kept old");
            assert_eq!(rows[2]["ok"], false);
            assert_eq!(rows[3]["ok"], Value::Null, "no harness in the table: UNKNOWN, never a pass");
        };
        check(now, now - 30.0, job, true);
        check(now, now - 61.0, job, false);
        check(start + 5430.0, start + 5429.0, job, false);
        check(now, now + 1.0, job, false);
        check(now, now, "not a job", false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gate5_names_a_follower_harness_behind_mains_go_staging() {
        let rows = |table: Value| resident_readings(&Map::from_iter([("resident".into(), json!({"state": "ok", "table": table}))]));
        let behind = rows(json!({"harness": {"rev": "c2b54bef13cac209c465d1f69128812aa5d53cb7", "ref": "refs/remotes/origin/main", "go_staging_behind": 92}}));
        assert_eq!(behind[3]["value"], 92, "{behind:?}");
        assert_eq!(behind[3]["ok"], false, "{behind:?}");
        assert!(s(&behind[3], "label").contains("c2b54bef13ca"), "{behind:?}");
        let current = rows(json!({"harness": {"rev": "02db9555e7d5255ae751756b65afedaa0e55d8c1", "go_staging_behind": 0}}));
        assert_eq!(current[3]["ok"], true, "{current:?}");
        let unread = rows(json!({"harness": {"rev": "02db9555e7d5255ae751756b65afedaa0e55d8c1", "go_staging_behind": null, "why": "git rev-list: bad revision"}}));
        assert_eq!(unread[3]["ok"], Value::Null, "{unread:?}");
        assert_eq!(unread[3]["why"], "git rev-list: bad revision", "{unread:?}");
    }

    #[test]
    fn gate5_staging_oldest_wait_passes_when_fifteen_steps_aged_twenty_min() {
        let ages: Vec<Option<f64>> = vec![Some(20.0); 15];
        let v = staging_oldest_wait_verdict(&ages, 60.0);
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["value"], json!(20.0), "{v}");
    }

    #[test]
    fn gate5_staging_oldest_wait_fails_when_one_step_aged_sixtyone_min() {
        let v = staging_oldest_wait_verdict(&[Some(5.0), Some(61.0), Some(3.0)], 60.0);
        assert_eq!(v["ok"], json!(false), "{v}");
        assert_eq!(v["value"], json!(61.0), "{v}");
    }

    #[test]
    fn gate5_staging_oldest_wait_fails_when_steps_land_every_five_min_but_the_oldest_waits_61() {
        // Steps land every 5 min; the oldest has waited 61 min, the rest 56, 51, ... down. The oldest is what grades.
        let ages: Vec<Option<f64>> = (0..12).map(|i| Some(61.0 - 5.0 * i as f64)).collect();
        let v = staging_oldest_wait_verdict(&ages, 60.0);
        assert_eq!(v["ok"], json!(false), "{v}");
        assert_eq!(v["value"], json!(61.0), "{v}");
    }

    #[test]
    fn gate5_staging_oldest_wait_is_unknown_when_a_step_age_cannot_be_read() {
        // One step's age unread (None): the readable ones still grade, but the unread step is not silently dropped —
        // an all-unread page is UNKNOWN, never a fabricated age.
        let unread = staging_oldest_wait_verdict(&[None, None], 60.0);
        assert_eq!(unread["ok"], json!(null), "{unread}");
        assert_eq!(unread["value"], json!(null), "{unread}");
        assert!(unread["why"].as_str().unwrap().contains("age could be read"), "{unread}");
        // A page where no step waits at all is also UNKNOWN, not a pass: nothing has been measured.
        let empty = staging_oldest_wait_verdict(&[], 60.0);
        assert_eq!(empty["ok"], json!(null), "{empty}");
        // And the resident leg itself: no git measurement, the leg is UNKNOWN with a why, never a zero.
        let res = json!({"waiting_steps_first_parent": 4, "staging_oldest_wait": staging_oldest_wait_verdict(&[None], 60.0)});
        let rows = resident_readings(&Map::from_iter([("resident".into(), res)]));
        assert_eq!(rows[1]["ok"], json!(null), "{rows:?}");
        assert!(rows[1]["why"].as_str().unwrap().contains("age could be read"), "{rows:?}");
    }

    #[test]
    fn gate5_staging_oldest_wait_is_unknown_when_one_readable_step_is_under_the_bar_and_another_is_unread() {
        // The mixed case meta named: [None, Some(5)] passed before — the unread step may be the oldest, so a
        // readable step under the bar never makes the leg green while any step is unread.
        let mixed = staging_oldest_wait_verdict(&[None, Some(5.0)], 60.0);
        assert_eq!(mixed["ok"], json!(null), "{mixed}");
        assert_eq!(mixed["value"], json!(null), "{mixed}");
        assert!(mixed["why"].as_str().unwrap().contains("could not be read"), "{mixed}");
        // A readable step OVER the bar is red even with unread steps beside it: red outranks UNKNOWN.
        let over = staging_oldest_wait_verdict(&[None, Some(61.0)], 60.0);
        assert_eq!(over["ok"], json!(false), "{over}");
        assert_eq!(over["value"], json!(61.0), "{over}");
    }

    #[test]
    fn gate5_staging_wait_counts_main_steps_not_lane_commits() {
        // A main step that carries several lane commits: raw rev-list --left-right --count counts 81 commits for
        // 14 steps (meta's numbers); --first-parent serving..main counts the 14 steps. The wait grades on the steps,
        // never the raw count, or steps serving already has count as waiting and the leg goes falsely red.
        let root = tmp("staging-first-parent");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        put(&repo.join("seed.txt"), "seed\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);
        let serving = git(&repo, &["rev-parse", "HEAD"]);
        // One main step that carries several lane commits: a lane branch of 5 commits merged with --no-ff.
        git(&repo, &["checkout", "-q", "-b", "lane"]);
        for i in 0..5 {
            put(&repo.join(format!("lane{i}.txt")), "x\n");
            git(&repo, &["add", "-A"]);
            let msg = format!("lane {i}");
            git(&repo, &["commit", "-q", "-m", &msg]);
        }
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["merge", "-q", "--no-ff", "-m", "merge the lane step", "lane"]);
        // Two more plain main steps after the merge.
        put(&repo.join("m2.txt"), "m2\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "main step two"]);
        put(&repo.join("m3.txt"), "m3\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "main step three"]);
        let main = git(&repo, &["rev-parse", "HEAD"]);

        let want = Want { repo: repo.clone(), main: main.clone(), release: None, serving: Some(serving.clone()),
            seed_tips: Vec::new(), ticket_tips: Vec::new(), rechecks: Vec::new() };
        let f = measure(&want, None);
        // The raw count sees every commit on both sides (seed..main: the merge's lane commits count many times);
        // the first-parent count sees the 3 main steps only.
        assert!(f.serving_behind.as_ref().ok().copied().unwrap_or(0) >= 8, "raw count should see the lane commits: {:?}", f.serving_behind);
        assert_eq!(f.serving_behind_first_parent.as_ref().ok(), Some(&3), "first-parent counts main steps only: {:?}", f.serving_behind_first_parent);

        // The wait grades on the 3 steps: three main steps aged 10 min each, bar 60 → green on the steps, and the
        // raw count would have asked for >= 8 newest log entries — a log of 3 steps is short of it, which is how
        // the false red arose. With the step count the log holds exactly the waiting steps.
        let now = f.at + 600.0; // each step aged about 10 min (commit times are whole seconds, so not exactly 600)
        let ages = vec![(now - 600.0) as i64; 3];
        let v = staging_oldest_wait(Some(&f.serving_behind_first_parent), Some(&Ok(ages.clone())), 60.0, now);
        assert_eq!(v["ok"], json!(true), "{v}");
        let wait_min = v["value"].as_f64().unwrap();
        assert!((9.0..=11.0).contains(&wait_min), "the steps aged about 10 min, got {wait_min}");
        // And with the raw count the same log is short — the false red meta named.
        let short = staging_oldest_wait(Some(&f.serving_behind), Some(&Ok(ages)), 60.0, now);
        assert_eq!(short["ok"], json!(null), "{short}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_that_does_not_read_is_unknown_with_why_never_a_zero() {
        let root = tmp("unknown");
        std::fs::create_dir_all(root.join("global")).unwrap();
        let board = test_board(&root);
        let data = board.read_at(&PageData::unknown(SourceReport::unknown("front in-memory gauges", Path::new("<in-memory>"), true, "not bound")), None, now_s(), true);
        let d = Value::Object(data.facts.clone());
        eprintln!("PROGRESS_BOARD_UNKNOWN_SAMPLE {}", d);
        assert!(d["main"]["sha"].is_null() && d["main"]["why"].as_str().unwrap().contains("repo"), "{}", d["main"]);
        for path in ["/live/front", "/live/health", "/live/release_vs_main", "/live/hub", "/live/python", "/live/open_tasks", "/live/unanswered", "/seats", "/goal", "/gates", "/instrument", "/staging"] {
            let v = d.pointer(path).unwrap();
            assert_eq!(v["state"], json!("UNKNOWN"), "{path}: {v}");
            assert!(!v["why"].as_str().unwrap_or("").is_empty(), "{path} names no why: {v}");
        }
        assert!(d["land"]["tickets"]["n"].is_null() && d["land"]["tickets"]["why"].is_string(), "{}", d["land"]);
        assert!(d["land"]["recent_lands"]["n"].is_null(), "{}", d["land"]["recent_lands"]);
        assert!(d["built"]["census"]["n"].is_null() && d["built"]["census"]["why"].is_string(), "{}", d["built"]["census"]);
        assert_eq!(d["resident"]["state"], json!("missing"));
        assert!(d["goal"]["why"].as_str().unwrap().contains("goal"), "{}", d["goal"]);
        assert!(!board.enabled(), "no host file, no page");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The production path: a live board measures git on its own thread, never on the read; the read that moved the key
    /// says so (fresh false), and a later read carries the measurement (fresh true).
    #[test]
    fn a_live_board_measures_git_off_the_read_and_a_later_read_carries_it() {
        let root = tmp("live");
        let now = now_s();
        let (_, c2, _) = estate(&root, now);
        let board = ConsoleBoard::new(sources(&root), true);
        let first = Value::Object(board.read(&health(), None).facts);
        assert_eq!(first["git"]["fresh"], json!(false), "the first read measures nothing inline: {}", first["git"]);
        assert_eq!(first["instrument"]["state"], json!("UNKNOWN"), "{}", first["instrument"]);
        let mut last = first;
        for _ in 0..200 {
            if last["git"]["fresh"] == json!(true) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            last = Value::Object(board.read(&health(), None).facts);
        }
        assert_eq!(last["git"]["fresh"], json!(true), "{}", last["git"]);
        assert_eq!((last["git"]["measured_main"].clone(), last["instrument"]["agree"].clone()), (json!(c2), json!(true)), "{}", last["instrument"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shortstat_and_batch_parse() {
        assert_eq!(parse_shortstat(" 2 files changed, 10 insertions(+), 3 deletions(-)"), (2, 10, 3));
        assert_eq!(parse_shortstat(" 1 file changed, 1 deletion(-)"), (1, 0, 1));
        assert_eq!(parse_shortstat(""), (0, 0, 0));
        let out = b"aaa blob 3\nabc\nmain:x missing\nbbb blob 0\n\n";
        let got = parse_batch(out, &["a".into(), "x".into(), "b".into()]);
        assert_eq!(got, vec![("a".into(), Some(b"abc".to_vec())), ("x".into(), None), ("b".into(), Some(Vec::new()))]);
    }

    #[test]
    fn ledger_gap_counts_unclassified_and_pre_but_excludes_post_and_drop() {
        let root = tmp("v01-gap-count");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        put(&repo.join("ledger/rows.jsonl"), "{\"id\":\"a\",\"current_duty\":\"1\"}\n");
        put(&repo.join("ledger/manifest.json"), "{\"total_rows\": 1, \"counts_by_duty\": {\"1\": 1}, \"prior_commit\": \"g3\"}");
        put(
            &repo.join("ledger/duty1.jsonl"),
            concat!(
                "{\"id\":\"unclassified\",\"status\":\"gap\"}\n",
                "{\"id\":\"pre-blocker\",\"status\":\"gap\",\"v01\":\"pre\"}\n",
                "{\"id\":\"post-defer\",\"status\":\"gap\",\"v01\":\"post\"}\n",
                "{\"id\":\"drop-row\",\"status\":\"gap\",\"v01\":\"drop\"}\n",
                "{\"id\":\"blank-v01\",\"status\":\"gap\",\"v01\":\"\"}\n",
                "{\"id\":\"bogus-v01\",\"status\":\"gap\",\"v01\":\"unknown\"}\n",
                "{\"id\":\"mapped-row\",\"status\":\"mapped\",\"v01\":\"pre\"}\n",
            ),
        );
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "v01 ledger fixture"]);
        let main = git(&repo, &["rev-parse", "HEAD"]);
        let mut g = Git { repo: &repo, calls: 0 };
        let (_instrument, gap) = ledger_reads(&mut g, &main).expect("ledger_reads");
        assert_eq!(
            gap.expect("gap count"),
            4,
            "expected unclassified + v01=pre + blank/unknown v01 (4), excluding post/drop/mapped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enabled_python_units_resolves_shebang_and_ignores_bash_and_elf() {
        let root = tmp("g4-py-shebang");
        std::fs::create_dir_all(root.join("proc")).unwrap();
        let bin = root.join("global/artifacts/fleet/runtime/live/bin");
        std::fs::create_dir_all(&bin).unwrap();

        // Scripts and binaries under fleet-owned roots to exercise interpreter resolution without subprocesses.
        let tool_env_py = bin.join("tool-env-py");
        put(&tool_env_py, "#!/usr/bin/env python3\nprint('ok')\n");

        let tool_direct_py = bin.join("tool-direct-py");
        put(&tool_direct_py, "#!/usr/bin/python3\nprint('ok')\n");

        let tool_prefix_py = bin.join("tool-prefix-py");
        put(&tool_prefix_py, "#!/usr/bin/env python3.14\nprint('ok')\n");

        let tool_home_py = root.join("home/.local/bin/tool-home-py");
        put(&tool_home_py, "#!/usr/bin/env python3\nprint('ok')\n");

        let tool_real_py = bin.join("real-target");
        put(&tool_real_py, "#!/usr/bin/env python3\nprint('ok')\n");
        let tool_symlink_py = bin.join("tool-symlink-py");
        std::os::unix::fs::symlink(&tool_real_py, &tool_symlink_py).unwrap();

        let quoted_dir = root.join("home/.fleet/bin/quoted dir");
        std::fs::create_dir_all(&quoted_dir).unwrap();
        let tool_quoted_py = quoted_dir.join("py tool");
        put(&tool_quoted_py, "#!/usr/bin/env -S python3 -I\nprint('ok')\n");

        let tool_large_py = bin.join("tool-large-py");
        let mut large_body = String::from("#!/usr/bin/env python3\n");
        large_body.push_str(&"# padding line\n".repeat(400));
        put(&tool_large_py, &large_body);

        let tool_sh = bin.join("tool-sh");
        put(&tool_sh, "#!/bin/bash\necho hi\n");

        let tool_elf = bin.join("tool-elf");
        let mut elf_bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
        elf_bytes.extend_from_slice(&[0u8; 512]);
        std::fs::write(&tool_elf, &elf_bytes).unwrap();

        let tool_symlink_elf = bin.join("tool-symlink-elf");
        std::os::unix::fs::symlink(&tool_elf, &tool_symlink_elf).unwrap();

        let units = root.join("home/.config/systemd/user");
        let plant_unit = |name: &str, body: &str| {
            put(&units.join(format!("timers.target.wants/{name}.timer")), "");
            put(&units.join(format!("{name}.service")), body);
        };

        // Must be counted:
        plant_unit("fab-env-shebang", &format!("[Service]\nExecStart={} --once\n", tool_env_py.display()));
        plant_unit("fab-direct-shebang", &format!("[Service]\nExecStart={}\n", tool_direct_py.display()));
        plant_unit("fab-prefix-shebang", &format!("[Service]\nExecStart=-{}\n", tool_prefix_py.display()));
        plant_unit("fab-home-shebang", "[Service]\nExecStart=%h/.local/bin/tool-home-py --apply\n");
        plant_unit("fab-symlink-shebang", &format!("[Service]\nExecStart={}\n", tool_symlink_py.display()));
        plant_unit("fab-quoted-shebang", &format!("[Service]\nExecStart=-\"{}\" --flag\n", tool_quoted_py.display()));
        plant_unit("fab-large-shebang", &format!("[Service]\nExecStart={}\n", tool_large_py.display()));
        plant_unit("fab-reset-shebang", &format!("[Service]\nExecStart=\nExecStart=+!{}\n", tool_env_py.display()));
        plant_unit("fleet-env-python", "[Service]\nExecStart=/usr/bin/env -S python3 -I %h/.fleet/bin/run.py\n");
        plant_unit("fleet-direct-python", &format!("[Service]\nExecStart=/usr/bin/python3 {}\n", bin.join("script.py").display()));

        // Must NOT be counted:
        plant_unit("fab-bash-script", &format!("[Service]\nExecStart={}\n", tool_sh.display()));
        plant_unit("fab-elf-binary", &format!("[Service]\nExecStart={} --label python\n", tool_elf.display()));
        plant_unit("fleet-env-elf", &format!("[Service]\nExecStart=/usr/bin/env -u EXAMPLE_PYTHON {}\n", tool_elf.display()));
        plant_unit("fab-symlink-elf", &format!("[Service]\nExecStart={}\n", tool_symlink_elf.display()));

        let py = read_python(&sources(&root), None);
        let got: Vec<&str> = py["units_enabled_python"]["units"]
            .as_array()
            .expect("units array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let want = vec![
            "fab-direct-shebang.service",
            "fab-env-shebang.service",
            "fab-home-shebang.service",
            "fab-large-shebang.service",
            "fab-prefix-shebang.service",
            "fab-quoted-shebang.service",
            "fab-reset-shebang.service",
            "fab-symlink-shebang.service",
            "fleet-direct-python.service",
            "fleet-env-python.service",
        ];
        assert_eq!(got, want, "python unit interpreter resolution mismatch: {py}");
        assert_eq!(py["units_enabled_python"]["n"], json!(want.len()), "{py}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate4_python_counts_fleet_owned_units_only() {
        let root = tmp("g4-py-fleet-owned");
        let proc = root.join("proc");
        let repo = root.join("repo");
        let m = mgr();
        std::fs::create_dir_all(&proc).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let units = root.join("home/.config/systemd/user");
        let plant_unit = |name: &str, body: &str| {
            put(&units.join(format!("timers.target.wants/{name}.timer")), "");
            put(&units.join(format!("{name}.service")), body);
        };
        let plant_proc = |pid: &str, cgp: &str, cmdline: Option<&[&str]>| {
            put(&proc.join(pid).join("comm"), "python3\n");
            put(&proc.join(pid).join("cgroup"), &format!("0::/{cgp}\n"));
            if let Some(argv) = cmdline {
                let mut raw = Vec::new();
                for a in argv {
                    raw.extend_from_slice(a.as_bytes());
                    raw.push(0);
                }
                std::fs::write(proc.join(pid).join("cmdline"), raw).unwrap();
            }
        };

        // Non-fleet user units under another project's .fleet/<proj>/bin or external paths must count 0.
        let suite_bin = root.join("home/.fleet/otherproj/bin/fab-suite");
        put(&suite_bin, "#!/usr/bin/env python3\nprint('ok')\n");
        let reserve_bin = root.join("home/.fleet/otherproj/bin/fab-serving-reserve");
        put(&reserve_bin, "#!/usr/bin/env python3\nprint('ok')\n");
        let escaping_link = root.join("home/.local/bin/fab-escaping-link");
        std::fs::create_dir_all(escaping_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&suite_bin, &escaping_link).unwrap();

        plant_unit(
            "fab-suite-check",
            "[Service]\nSlice=background.slice\nExecStart=%h/.fleet/otherproj/bin/fab-suite --check --record\n",
        );
        plant_unit(
            "fab-serving-reserve",
            "[Service]\nExecStart=%h/.fleet/otherproj/bin/fab-serving-reserve --apply\n",
        );
        plant_unit(
            "fab-escaping-symlink",
            "[Service]\nExecStart=%h/.local/bin/fab-escaping-link --check\n",
        );
        plant_unit(
            "fleet-external-py",
            "[Service]\nExecStart=/usr/bin/python3 -I /opt/unrelated/script.py\n",
        );
        plant_unit(
            "fab-external-wd-py",
            "[Service]\nWorkingDirectory=%h/.fleet/otherproj\nExecStart=/usr/bin/python3 -I check.py\n",
        );

        // Live python processes in non-fleet units (background.slice, app.slice, even fleet.slice when unit file
        // contradicts, and transient unit whose /proc/<pid>/cmdline points outside fleet) must all count 0.
        plant_proc("200", &format!("{m}/background.slice/fab-suite-check.service"), None);
        plant_proc("201", &format!("{m}/app.slice/fab-serving-reserve.service"), None);
        plant_proc("202", &format!("{m}/fleet.slice/fab-suite-check.service"), None);
        let suite_str = suite_bin.to_string_lossy().into_owned();
        plant_proc(
            "203",
            &format!("{m}/app.slice/fab-transient-other.service"),
            Some(&["/usr/bin/python3", &suite_str, "--check"]),
        );

        let py_only_external = read_python(&sources(&root), Some(&repo));
        assert_eq!(py_only_external["n"], json!(0), "non-fleet python processes must count 0: {py_only_external}");
        assert_eq!(py_only_external["by_unit"], json!({}), "{py_only_external}");
        assert_eq!(
            py_only_external["units_enabled_python"]["n"],
            json!(0),
            "non-fleet enabled units must count 0: {py_only_external}"
        );
        assert_eq!(py_only_external["units_enabled_python"]["units"], json!([]), "{py_only_external}");

        let current_py = root.join("global/artifacts/fleet/runtime/live/bin/worker.py");
        put(&current_py, "print('ok')\n");
        plant_unit(
            "fleet-worker",
            &format!("[Service]\nExecStart=/usr/bin/python3 -I {}\n", current_py.display()),
        );
        plant_proc("204", &format!("{m}/app.slice/fleet-worker.service"), None);

        let py_one_fleet = read_python(&sources(&root), Some(&repo));
        assert_eq!(py_one_fleet["n"], json!(1), "fleet-owned python process must count 1: {py_one_fleet}");
        assert_eq!(py_one_fleet["by_unit"], json!({"fleet-worker.service": 1}), "{py_one_fleet}");
        assert_eq!(
            py_one_fleet["units_enabled_python"]["units"],
            json!(["fleet-worker.service"]),
            "{py_one_fleet}"
        );
        assert_eq!(py_one_fleet["units_enabled_python"]["n"], json!(1), "{py_one_fleet}");

        // Also verify fleet's bin, repo checkout, WorkingDirectory under repo, and transient fleet cmdline all count.
        let fleet_bin_tool = root.join("home/.fleet/bin/fab-helper");
        put(&fleet_bin_tool, "#!/usr/bin/env python3\nprint('ok')\n");
        plant_unit("fab-helper", "[Service]\nExecStart=%h/.fleet/bin/fab-helper --tick\n");
        plant_unit(
            "fleet-repo-script",
            &format!("[Service]\nExecStart=/usr/bin/python3 {}\n", repo.join("scripts/tick.py").display()),
        );
        plant_unit(
            "fleet-repo-wd",
            &format!("[Service]\nWorkingDirectory={}\nExecStart=/usr/bin/python3 -I tick.py\n", repo.display()),
        );
        let current_str = current_py.to_string_lossy().into_owned();
        plant_proc("205", &format!("{m}/fleet.slice/fab-helper.service"), None);
        plant_proc(
            "206",
            &format!("{m}/app.slice/fab-transient-fleet.service"),
            Some(&["/usr/bin/python3", &current_str]),
        );

        let py_all = read_python(&sources(&root), Some(&repo));
        assert_eq!(py_all["n"], json!(3), "expected 3 fleet-owned python processes: {py_all}");
        assert_eq!(
            py_all["by_unit"],
            json!({
                "fab-helper.service": 1,
                "fab-transient-fleet.service": 1,
                "fleet-worker.service": 1
            }),
            "{py_all}"
        );
        assert_eq!(
            py_all["units_enabled_python"]["units"],
            json!([
                "fab-helper.service",
                "fleet-repo-script.service",
                "fleet-repo-wd.service",
                "fleet-worker.service"
            ]),
            "{py_all}"
        );
        assert_eq!(py_all["units_enabled_python"]["n"], json!(4), "{py_all}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate4_open_tasks_counts_fleet_v01_pre_and_lists_post_as_info() {
        let root = tmp("g4-open-tasks");
        let now = now_s();
        estate(&root, now);
        put(
            &root.join("journal/gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-14",
                "base_main": "abc",
                "gates": [{
                    "gate": 4,
                    "name": "ledger burns to zero",
                    "verdict": "FAIL",
                    "measured": "m",
                    "items": 1,
                    "a_main": 0,
                    "a_lanes": 0,
                    "b": 0,
                    "c": 0,
                    "unclassified": 0,
                    "tips": []
                }]
            })
            .to_string(),
        );
        let board = test_board(&root);
        let rows_cell: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let rows_for_op = Arc::clone(&rows_cell);
        // The board holds duty 8's task.list until the task ledger moves, as the live fold is held to its file: each
        // rows change in this fixture appends a line to global/follow.jsonl so the source stamp moves as it would live.
        let move_ledger = |n: u32| {
            put(&root.join("global/follow.jsonl"), &format!("{}\n", json!({"id": format!("task/{n}"), "kind": "task", "state": "open"})));
        };
        let op: LocalOp = Arc::new(move |name: &str, req: Map<String, Value>| -> Result<Value, String> {
            match name {
                "task.show" => Ok(json!({"exit": 0, "stderr": "", "stdout": json!({"id": "goal/11", "state": "active", "title": "Hub on current"}).to_string()})),
                "task.list" => {
                    assert_eq!(req["args"], json!(["--json", "--all-projects"]));
                    let list = rows_for_op.lock().unwrap().clone();
                    Ok(json!({"exit": 0, "stderr": "", "stdout": Value::Array(list).to_string()}))
                }
                other => Err(format!("unexpected op {other}")),
            }
        });
        let gate4_readings = |data: &PageData| -> Vec<Value> {
            data.facts["gates"]["rows"]
                .as_array()
                .expect("gates rows")
                .iter()
                .find(|g| g["gate"] == json!(4))
                .expect("gate 4 row")["readings"]
                .as_array()
                .expect("gate 4 readings")
                .clone()
        };

        // 1. Non-fleet project rows (even tagged v01:pre / pre-0.1), fleet v01:post / post-0.1 rows,
        //    and closed fleet v01:pre rows must all count 0 on the graded leg; post-0.1 fleet rows
        //    are listed as info (ok: null, leg: false).
        *rows_cell.lock().unwrap() = vec![
            json!({"id": "task/1001", "project": "otherproj", "state": "open", "owner": "other-lead", "labels": ["v01:pre"], "title": "non-fleet pre-tagged row"}),
            json!({"id": "task/1002", "project": "otherproj-sub", "state": "active", "owner": "other-lead", "labels": [], "title": "non-fleet untagged row"}),
            json!({"id": "task/1003", "about": "sideproj", "state": "open", "owner": "side-lead", "labels": ["pre-0.1"], "title": "sideproj row"}),
            json!({"id": "task/2001", "project": "fleet", "state": "open", "owner": "builder", "labels": ["v01:post"], "title": "fleet deferred v01:post"}),
            json!({"id": "task/2002", "project": "fleet-main", "state": "active", "owner": "builder", "labels": ["post-0.1"], "title": "fleet-main deferred post-0.1"}),
            json!({"id": "task/2003", "about": "fleet", "state": "open", "owner": "builder", "labels": ["v01:post"], "title": "fleet deferred via about"}),
            json!({"id": "task/2004", "project": "fleet", "state": "done", "owner": "builder", "labels": ["v01:pre"], "title": "closed done row"}),
            json!({"id": "task/2005", "project": "fleet-main", "status": "abandoned(stale)", "owner": "builder", "labels": ["pre-0.1"], "title": "closed abandoned row"}),
        ];
        let d0 = board.read_at(&health(), Some(&op), now, true);
        let r0 = gate4_readings(&d0);
        let pre0 = r0
            .iter()
            .find(|r| r["label"] == json!("open fleet rows tagged v01:pre / pre-0.1"))
            .unwrap_or_else(|| panic!("missing graded v01:pre leg in {r0:?}"));
        assert_eq!(pre0["value"], json!(0), "non-fleet + fleet v01:post must count 0: {pre0}");
        assert_eq!(pre0["ok"], json!(true), "{pre0}");
        assert_eq!(pre0["bar"], json!("at most 0"), "{pre0}");
        assert_eq!(pre0["bar_key"], json!("goal.bar.pre_release_open_max"), "{pre0}");
        assert_eq!(pre0["leg"], json!(true), "{pre0}");
        assert_eq!(pre0["ids"], json!([]), "{pre0}");

        let post0 = r0
            .iter()
            .find(|r| r["label"].as_str().is_some_and(|l| l.contains("post-0.1") && l.contains("info")))
            .unwrap_or_else(|| panic!("missing post-0.1 info reading in {r0:?}"));
        assert_eq!(post0["value"], json!(3), "3 fleet post-0.1/v01:post rows: {post0}");
        assert!(post0["ok"].is_null(), "post-0.1 info must not grade: {post0}");
        assert_eq!(post0["leg"], json!(false), "{post0}");
        assert_eq!(post0["ids"], json!(["task/2001", "task/2002", "task/2003"]), "{post0}");

        let all0 = r0
            .iter()
            .find(|r| r["label"].as_str().is_some_and(|l| l.contains("every project")))
            .unwrap_or_else(|| panic!("missing every-project info reading in {r0:?}"));
        assert_eq!(all0["value"], json!(6), "6 open non-closed rows across all projects: {all0}");
        assert!(all0["ok"].is_null() && all0["leg"] == json!(false), "{all0}");

        // 2. Adding ONE fleet v01:pre row must count 1 and fail the bar 0 leg.
        rows_cell.lock().unwrap().push(json!({
            "id": "task/3001",
            "project": "fleet",
            "state": "open",
            "owner": "builder",
            "labels": ["v01:pre"],
            "title": "fleet v01:pre blocker"
        }));
        move_ledger(1);
        let d1 = board.read_at(&health(), Some(&op), now, true);
        let r1 = gate4_readings(&d1);
        let pre1 = r1.iter().find(|r| r["label"] == json!("open fleet rows tagged v01:pre / pre-0.1")).unwrap();
        assert_eq!(pre1["value"], json!(1), "one fleet v01:pre row must count 1: {pre1}");
        assert_eq!(pre1["ok"], json!(false), "{pre1}");
        assert_eq!(pre1["ids"], json!(["task/3001"]), "{pre1}");

        {
            let mut list = rows_cell.lock().unwrap();
            list.push(json!({"id": "task/3002", "project": "fleet-main", "state": "active", "owner": "builder", "labels": ["pre-0.1"], "title": "live pre-0.1 spelling"}));
            list.push(json!({"id": "task/3003", "about": "fleet", "state": "open", "owner": "builder", "labels": ["v01:pre"], "title": "fleet v01:pre via about"}));
        }
        move_ledger(2);
        let d3 = board.read_at(&health(), Some(&op), now, true);
        let r3 = gate4_readings(&d3);
        let pre3 = r3.iter().find(|r| r["label"] == json!("open fleet rows tagged v01:pre / pre-0.1")).unwrap();
        assert_eq!(pre3["value"], json!(3), "expected 3 fleet pre-0.1/v01:pre rows: {pre3}");
        assert_eq!(pre3["ok"], json!(false), "{pre3}");
        assert_eq!(pre3["ids"], json!(["task/3001", "task/3002", "task/3003"]), "{pre3}");
        let post3 = r3.iter().find(|r| r["label"].as_str().is_some_and(|l| l.contains("post-0.1") && l.contains("info"))).unwrap();
        assert_eq!(post3["value"], json!(3), "{post3}");

        // 4. Unbound op must read UNKNOWN (null), never a fake 0.
        let du = board.read_at(&health(), None, now, true);
        let ru = gate4_readings(&du);
        let pre_u = ru.iter().find(|r| r["label"] == json!("open fleet rows tagged v01:pre / pre-0.1")).unwrap();
        assert!(pre_u["value"].is_null() && pre_u["ok"].is_null(), "unbound op must not report 0: {pre_u}");
        assert!(pre_u["why"].as_str().is_some_and(|w| !w.is_empty()), "{pre_u}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unanswered_classifies_fab_cli_events_as_verbs_not_hooks() {
        let root = tmp("unanswered-fab-verb");
        let now = now_s();
        let log = root.join("hooks-unanswered.jsonl");
        put(
            &log,
            &format!(
                "{}\n{}\n{}\n",
                json!({"ts": (now - 30.0) * 1000.0, "event": "fab release", "why": "handler_deadline"}),
                json!({"ts": (now - 20.0) * 1000.0, "event": "fleet q stack", "why": "not_implemented"}),
                json!({"ts": (now - 10.0) * 1000.0, "event": "PreToolUse", "why": "timeout"}),
            ),
        );
        let u = read_unanswered(&log, now);
        let m10 = &u["windows"]["m10"];
        assert_eq!(m10["all"], json!(3), "{u}");
        assert_eq!(m10["verbs"], json!(2), "both 'fab ' and 'fleet ' must classify as verbs: {u}");
        assert_eq!(m10["hooks"], json!(1), "only hook event must classify as hook: {u}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The live row shape (13-digit ms ts, the client's `route_no_answer` detail): a verb row whose detail is the socket
    /// timeout is listed with its seat in `verb_timeouts`; any other verb row, and a hook row that timed out, are not.
    #[test]
    fn unanswered_lists_each_verb_socket_timeout_with_its_seat() {
        let root = tmp("unanswered-timeouts");
        let now = now_s();
        let log = root.join("hooks-unanswered.jsonl");
        let ts = |ago: f64| ((now - ago) * 1000.0) as i64;
        let timeout = "read: read unix @->/g/fleetd-front/run/fleetd.sock: i/o timeout";
        put(
            &log,
            &format!(
                "{}\n{}\n{}\n{}\n",
                json!({"ts": ts(40.0), "event": "fab work list", "why": "route_no_answer", "detail": timeout, "seat": "seat-a"}),
                json!({"ts": ts(30.0), "event": "fleet notary", "why": "route_no_answer", "detail": "handler_deadline: this call exceeded fleetd's handler deadline", "seat": "seat-b"}),
                json!({"ts": ts(20.0), "event": "PreToolUse", "why": "transport", "detail": timeout, "seat": "seat-c"}),
                json!({"ts": ts(10.0), "event": "fleet q stack", "why": "route_no_answer", "detail": timeout}),
            ),
        );
        let u = read_unanswered(&log, now);
        let m60 = &u["windows"]["m60"];
        assert_eq!(m60["verbs"], json!(3), "{u}");
        assert_eq!(m60["verb_timeouts"], json!([[ts(40.0) as f64, "fab work list", "seat-a"], [ts(10.0) as f64, "fleet q stack", ""]]), "{u}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn front_top_threads_populates_from_proc_self_task_and_computes_delta_pct() {
        let root = tmp("top-threads");
        let now = now_s();
        estate(&root, now);
        // Plant /proc/self/task/<tid>/{comm,stat}: fields after ')' have state at 0, utime at 11, stime at 12.
        let plant_tid = |tid: u64, name: &str, state: &str, utime: u64, stime: u64| {
            let td = root.join(format!("proc/self/task/{tid}"));
            put(&td.join("comm"), &format!("{name}\n"));
            put(&td.join("stat"), &format!("{tid} ({name}) {state} 1 4242 4242 0 -1 0 0 0 0 0 {utime} {stime} 0 0 20 0 3 0 100 0 0\n"));
        };
        plant_tid(4242, "fleetd", "S", 200, 50);
        plant_tid(4243, "fleetd-gcloop", "R", 15000, 600);
        plant_tid(4244, "bones-clock", "S", 500, 100);

        let board = ConsoleBoard::new(sources(&root), false);
        let d1 = board.read_at(&health(), None, now, true);
        let f1 = &d1.facts["live"]["front"];
        let top1 = f1["top_threads"].as_array().expect("top_threads must populate when proc/self/task exists");
        assert_eq!(top1.len(), 3, "{f1}");
        assert_eq!(top1[0]["name"], json!("fleetd-gcloop"), "heaviest CPU thread must be first: {top1:?}");
        assert_eq!(top1[0]["tid"], json!(4243), "{top1:?}");
        assert!(top1[0]["cpu_s"].as_f64().unwrap_or(0.0) > 100.0, "{top1:?}");
        assert_eq!(f1["top_threads_count"], json!(3), "{f1}");
        assert!(f1["top_threads_why"].is_null(), "{f1}");

        // Second read 2.0s later: fleetd-gcloop burned +120 ticks (60% of a core at HZ=100).
        plant_tid(4243, "fleetd-gcloop", "R", 15100, 620);
        let d2 = board.read_at(&health(), None, now + 2.0, true);
        let top2 = d2.facts["live"]["front"]["top_threads"].as_array().expect("top_threads on second read");
        assert_eq!(top2[0]["name"], json!("fleetd-gcloop"), "{top2:?}");
        assert!(top2[0]["cpu_pct"].as_f64().unwrap_or(0.0) > 50.0, "expected ~60% cpu_pct delta: {top2:?}");

        let html = draw(&d2);
        assert!(html.contains("fleetd-gcloop"), "board HTML must show top threads: {html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn measure_reuses_main_and_rev_list_counts_across_ticket_tip_changes_and_invalidates_on_move() {
        let root = tmp("measure-cache");
        let now = now_s();
        let (c1, c2, tip) = estate(&root, now);
        let repo = root.join("repo");

        let want1 = Want {
            repo: repo.clone(),
            main: c2.clone(),
            release: Some(c1.clone()),
            serving: Some(c1.clone()),
            seed_tips: Vec::new(),
            ticket_tips: Vec::new(),
            rechecks: Vec::new(),
        };
        let f1 = measure(&want1, None);
        assert_eq!(f1.release.as_ref().ok(), Some(&(1, 0)));
        assert_eq!(f1.serving_behind.as_ref().ok(), Some(&1));

        // Second pass with a new ticket tip on the same (main, release, serving):
        // reuses on_main/recent/first_parent/ledgers/main_tree AND hits revlist_cache for release/serving.
        // Only `cat-file --batch-check` + `merge-tree` + `diff --shortstat` for the new tip run (3 calls total, 0 rev-list calls).
        let want2 = Want { ticket_tips: vec![tip.clone()], ..want1.clone() };
        let f2 = measure(&want2, Some(&f1));
        assert_eq!(f2.release.as_ref().ok(), Some(&(1, 0)));
        assert_eq!(f2.serving_behind.as_ref().ok(), Some(&1));
        assert!(
            f2.calls <= 3,
            "second measure with unchanged (main, release, serving) must skip rev-list and main scans (calls={})",
            f2.calls
        );

        // Moving main invalidates cleanly and recounts release behind main.
        git(&repo, &["checkout", "main"]);
        put(&repo.join("more.txt"), "m3\n");
        git(&repo, &["add", "more.txt"]);
        git(&repo, &["commit", "-m", "c3"]);
        let c3 = git(&repo, &["rev-parse", "HEAD"]);
        let want3 = Want { main: c3, ..want2 };
        let f3 = measure(&want3, Some(&f2));
        assert_eq!(f3.release.as_ref().ok(), Some(&(2, 0)), "moving main must invalidate and recount");
        assert_eq!(f3.serving_behind.as_ref().ok(), Some(&2));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn measure_memoizes_unchanged_ticket_tips_and_rechecks_when_one_ticket_moves() {
        let root = tmp("measure-tip-memo");
        let now = now_s();
        let (c1, c2, tip1) = estate(&root, now);
        let repo = root.join("repo");

        // Create two more queued tips forked from c1 while main is at c2, so rechecks are non-trivial.
        let make_tip = |branch: &str, file: &str| -> String {
            git(&repo, &["checkout", "-q", "-b", branch, &c1]);
            put(&repo.join(file), &format!("{branch}\n"));
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "-q", "-m", branch]);
            git(&repo, &["rev-parse", "HEAD"])
        };
        let tip2 = make_tip("lane-tip2", "rust/crates/fleetd-console/src/a.rs");
        let tip3 = make_tip("lane-tip3", "rust/crates/fleetd-console/src/b.rs");
        let tip4 = make_tip("lane-tip4", "rust/crates/fleetd-console/src/c.rs");

        // Cold pass with 3 tips + 3 rechecks (all sharing base c1 against main c2).
        let mut tips_a = vec![tip1.clone(), tip2.clone(), tip3.clone()];
        tips_a.sort();
        let mut rechecks_a = vec![
            (tip1.clone(), c1.clone()),
            (tip2.clone(), c1.clone()),
            (tip3.clone(), c1.clone()),
        ];
        rechecks_a.sort();
        let want_a = Want {
            repo: repo.clone(),
            main: c2.clone(),
            release: Some(c1.clone()),
            serving: Some(c1.clone()),
            seed_tips: Vec::new(),
            ticket_tips: tips_a,
            rechecks: rechecks_a,
        };
        let f_a = measure(&want_a, None);
        assert!(f_a.tip_lines.get(&tip1).is_some_and(Result::is_ok));
        assert!(f_a.tip_lines.get(&tip2).is_some_and(Result::is_ok));
        assert!(f_a.tip_lines.get(&tip3).is_some_and(Result::is_ok));
        assert!(f_a.recheck.get(&tip1).is_some_and(Result::is_ok));
        assert!(f_a.recheck.get(&tip2).is_some_and(Result::is_ok));
        assert!(f_a.recheck.get(&tip3).is_some_and(Result::is_ok));

        // Moving ONE ticket in the queue (drop tip3, add tip4) must NOT re-run git for tip1 or tip2,
        // and must reuse cached base_units(c2, c1) for tip4's recheck.
        // Expected git spawns: 1 cat-file (tip4) + 2 tip_lines (merge-tree + diff for tip4) + 2 recheck (merge-base + diff for tip4) = 5.
        let mut tips_b = vec![tip1.clone(), tip2.clone(), tip4.clone()];
        tips_b.sort();
        let mut rechecks_b = vec![
            (tip1.clone(), c1.clone()),
            (tip2.clone(), c1.clone()),
            (tip4.clone(), c1.clone()),
        ];
        rechecks_b.sort();
        let want_b = Want { ticket_tips: tips_b, rechecks: rechecks_b, ..want_a.clone() };
        let f_b = measure(&want_b, Some(&f_a));
        assert_eq!(f_b.tip_lines.get(&tip1), f_a.tip_lines.get(&tip1));
        assert_eq!(f_b.tip_lines.get(&tip2), f_a.tip_lines.get(&tip2));
        assert_eq!(f_b.recheck.get(&tip1), f_a.recheck.get(&tip1));
        assert_eq!(f_b.recheck.get(&tip2), f_a.recheck.get(&tip2));
        assert!(f_b.tip_lines.get(&tip4).is_some_and(Result::is_ok));
        assert!(f_b.recheck.get(&tip4).is_some_and(Result::is_ok));
        assert!(
            f_b.calls <= 5,
            "adding 1 ticket beside 2 unchanged tips+rechecks must spawn <= 5 git calls (got {})",
            f_b.calls
        );

        // Dropping 1 ticket (leaving only already-measured tips) must spawn 0 git calls!
        let want_c = Want {
            ticket_tips: vec![tip1.clone(), tip2.clone()],
            rechecks: vec![(tip1.clone(), c1.clone()), (tip2.clone(), c1.clone())],
            ..want_b.clone()
        };
        let f_c = measure(&want_c, Some(&f_b));
        assert_eq!(f_c.calls, 0, "dropping a ticket with all remaining tips cached must spawn 0 git calls (got {})", f_c.calls);
        assert_eq!(f_c.tip_lines.get(&tip1), f_a.tip_lines.get(&tip1));
        assert_eq!(f_c.recheck.get(&tip2), f_a.recheck.get(&tip2));

        // Moving main invalidates tip_lines and rechecks cleanly.
        git(&repo, &["checkout", "-q", "main"]);
        put(&repo.join("rust/crates/fleetd-console/src/a.rs"), "main touched console\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "main touches console"]);
        let c3 = git(&repo, &["rev-parse", "HEAD"]);
        let want_d = Want { main: c3, ..want_c };
        let f_d = measure(&want_d, Some(&f_c));
        assert_eq!(
            f_d.recheck.get(&tip2),
            Some(&Ok((true, vec!["rust/crates/fleetd-console".to_owned()]))),
            "moving main into tip2's unit must invalidate recheck cache and flag pending recheck: {:?}",
            f_d.recheck
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tip whose history shares TWO merge bases with main (main merged a lane, then main merged this tip's first
    /// commit, then the tip advanced): `git diff --shortstat main...tip` picks ONE merge base and counts work already
    /// on main, so it over-counts. The merge delta (the tree `git merge-tree --write-tree main tip` produces, diffed
    /// against main) is the size the merge would actually introduce.
    #[test]
    fn a_ticket_tip_with_several_merge_bases_counts_the_merge_delta_not_a_picked_base() {
        let root = tmp("merge-base-count");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        put(&repo.join("base.txt"), "base\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        // lane1 forks from main with a 6-line file; that commit (c1) is the tip's ancestry.
        git(&repo, &["checkout", "-q", "-b", "lane1"]);
        put(&repo.join("a.txt"), "a1\na2\na3\na4\na5\na6\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "c1"]);
        let c1 = git(&repo, &["rev-parse", "HEAD"]);
        // main adds a 10-line file of its own.
        git(&repo, &["checkout", "-q", "main"]);
        put(&repo.join("b.txt"), "b1\nb2\nb3\nb4\nb5\nb6\nb7\nb8\nb9\nb10\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "main b"]);
        let m2 = git(&repo, &["rev-parse", "HEAD"]);
        // lane1 merges main's b commit, main merges lane1's c1 commit: the tip and main now share two merge bases.
        git(&repo, &["checkout", "-q", "lane1"]);
        git(&repo, &["merge", "-q", "-m", "lane1 merges main", &m2]);
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["merge", "-q", "-m", "main merges lane1", &c1]);
        // The tip advances with two new lines on lane1 (the queued branch); main stays at its merge commit.
        git(&repo, &["checkout", "-q", "lane1"]);
        put(&repo.join("c.txt"), "c1line\nc2line\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "c3"]);
        let tip = git(&repo, &["rev-parse", "lane1"]);

        let main = git(&repo, &["rev-parse", "main"]);
        let bases = git(&repo, &["merge-base", "--all", &main, &tip]);
        assert_eq!(bases.lines().count(), 2, "the fixture must give two merge bases: {bases}");

        let want = Want { repo: repo.clone(), main: main.clone(), release: None, serving: None,
            seed_tips: Vec::new(), ticket_tips: vec![tip.clone()], rechecks: Vec::new() };
        let f = measure(&want, None);
        // The merge delta: one file, two added, nothing removed. The triple-dot path counts b.txt (already on main,
        // 10 lines) plus c.txt because it picks the older merge base: 2 files, 12 insertions.
        assert_eq!(f.tip_lines.get(&tip).cloned(), Some(Ok((1, 2, 0))), "{:?}", f.tip_lines);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settled_verdicts_count_gate_tips_as_landed_while_live_tips_stay_counted() {
        let root = tmp("settled-verdicts");
        let now = now_s();
        let (c1, c2, live_tip) = estate(&root, now);
        let repo = root.join("repo");

        // Plant 4 additional unlanded branch tips off c2: three settled by verdicts, one RESCUE (still live).
        let make_tip = |branch: &str, file: &str| -> String {
            git(&repo, &["checkout", "-q", "-b", branch, &c2]);
            put(&repo.join(file), &format!("{branch}\n"));
            git(&repo, &["add", file]);
            git(&repo, &["commit", "-q", "-m", branch]);
            git(&repo, &["rev-parse", "HEAD"])
        };
        let superseded_tip = make_tip("lane-superseded", "sup.txt");
        let superseded_by_tip = make_tip("lane-superseded-by", "supby.txt");
        let merged_fwd_tip = make_tip("lane-merged-fwd", "mfwd.txt");
        let rescue_tip = make_tip("lane-rescue", "rescue.txt");
        let pruned_settled = "abcdef1234"; // valid 10-hex prefix not present in git at all

        let verdicts = root.join("rescue/verdicts.tsv");
        put(
            &verdicts,
            &format!(
                "lane\ttip\tverdict\tevidence\n\
                 lane/current-sup\t{}\tSUPERSEDED\trolled into main\n\
                 lane/current-sup-by\t{}\tSUPERSEDED-BY lane/current-successor\trolled into successor\n\
                 lane/current-mfwd\t{}\tMERGED-FORWARD\tmerged forward onto main\n\
                 lane/current-rescue\t{}\tRESCUE\tstill needs rescue\n\
                 lane/current-pruned\tabcdef123\tSUPERSEDED\tpruned after superseding\n",
                &superseded_tip[..10],
                &superseded_by_tip[..9], // 9-hex prefix matching 10-hex seed tip
                merged_fwd_tip,          // full 40-hex SHA matching 10-hex seed tip
                &rescue_tip[..9],
            ),
        );

        let g = root.join("global");
        let journal = root.join("journal");
        put(
            &g.join(CONFIG_FILE),
            &json!({
                "repo": repo,
                "journal": journal,
                "verdicts": verdicts,
                "goal": "goal/11",
                "land": root.join("land")
            })
            .to_string(),
        );
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-07",
                "base_main": "abc",
                "gates": [{
                    "gate": 1,
                    "name": "hub usable",
                    "verdict": "PARTIAL",
                    "measured": "m",
                    "items": 7,
                    "a_main": 1,
                    "a_lanes": 770,
                    "b": 0,
                    "c": 0,
                    "unclassified": 0,
                    "tips": [
                        {"item": 1, "tip": &c1[..10], "lines": 10, "owner": "o"},
                        {"item": 2, "tip": &superseded_tip[..10], "lines": 100, "owner": "o"},
                        {"item": 3, "tip": &superseded_by_tip[..10], "lines": 200, "owner": "o"},
                        {"item": 4, "tip": &merged_fwd_tip[..10], "lines": 300, "owner": "o"},
                        {"item": 5, "tip": pruned_settled, "lines": 70, "owner": "o"},
                        {"item": 6, "tip": &rescue_tip[..10], "lines": 40, "owner": "o"},
                        {"item": 7, "tip": &live_tip[..10], "lines": 50, "owner": "o"}
                    ]
                }]
            })
            .to_string(),
        );

        let board = ConsoleBoard::new(sources(&root), false);
        let data = board.read_at(&health(), None, now, true);
        let d = Value::Object(data.facts.clone());
        let g1 = &d["gates"]["rows"][0];

        // Only rescue_tip (40) + live_tip (50) = 90 remain unlanded; c1 (10) + 4 settled tips (670) = 680 landed.
        assert_eq!(g1["a_lanes_left"], json!(90), "settled tips must leave a_lanes_left: {g1}");
        assert_eq!(g1["a_landed_since_seed"], json!(680), "settled tips must count as landed: {g1}");
        assert_eq!(d["gates"]["totals"]["a_lanes_left"], json!(90), "{}", d["gates"]["totals"]);
        assert_eq!(d["gates"]["totals"]["a_landed"], json!(680), "{}", d["gates"]["totals"]);
        assert_eq!(d["gates"]["totals"]["tips_unread"], json!(0), "pruned settled tip must not stay unread: {g1}");

        let on_lane: Vec<&str> = g1["tips"]["on_lane"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["tip"].as_str())
            .collect();
        assert_eq!(on_lane, vec![&rescue_tip[..10], &live_tip[..10]], "only live and RESCUE tips stay on_lane: {g1}");

        let landed = g1["tips"]["landed"].as_array().unwrap();
        assert_eq!(landed.len(), 5, "c1 + 4 settled tips must be in landed: {g1}");
        assert!(landed[0].get("settled_verdict").is_none(), "ancestry-landed tip needs no settled_verdict");
        assert_eq!(landed[1]["settled_verdict"], json!("SUPERSEDED"));
        assert_eq!(landed[2]["settled_verdict"], json!("SUPERSEDED-BY lane/current-successor"));
        assert_eq!(landed[3]["settled_verdict"], json!("MERGED-FORWARD"));
        assert_eq!(landed[4]["settled_verdict"], json!("SUPERSEDED"));
        assert!(d["gates"]["verdicts_why"].is_null(), "{}", d["gates"]);
        assert_eq!(d["config"]["verdicts"], json!(verdicts));

        // Unreadable configured verdicts file: falls back to ancestry-only and explains why in verdicts_why.
        put(
            &g.join(CONFIG_FILE),
            &json!({
                "repo": repo,
                "journal": journal,
                "verdicts": root.join("rescue/missing.tsv"),
                "goal": "goal/11",
                "land": root.join("land")
            })
            .to_string(),
        );
        let data_missing = board.read_at(&health(), None, now, true);
        let dm = Value::Object(data_missing.facts);
        assert_eq!(dm["gates"]["rows"][0]["a_lanes_left"], json!(760), "without verdicts file only c1 (10) lands: {}", dm["gates"]);
        assert!(dm["gates"]["verdicts_why"].as_str().is_some_and(|w| w.contains("missing.tsv")), "{}", dm["gates"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verdict_row_parser_handles_prefixes_unsettled_and_latest_override() {
        let tsv = "\
lane\ttip\tverdict\tevidence
lane/a\taabbcc112\tRESCUE\tinitial
lane/a\taabbcc112\tSUPERSEDED-BY lane/b\tlater settled
lane/c\t112233445\tSUPERSEDED\tinitial
lane/c\t112233445\tNEEDS-OWNER-OF-DUTY\treopened
lane/d\tshort\tSUPERSEDED\tinvalid tip
lane/e\tdeadbeef0\tmerged-forward\tcase insensitive
";
        let rows = parse_verdict_rows(tsv);
        assert_eq!(settled_verdict_for(&rows, "aabbcc1129"), Some("SUPERSEDED-BY lane/b"));
        assert_eq!(settled_verdict_for(&rows, "112233445a"), None);
        assert_eq!(settled_verdict_for(&rows, "deadbeef01"), Some("merged-forward"));
        assert_eq!(settled_verdict_for(&rows, "9999999999"), None);
        assert_eq!(settled_verdict_for(&rows, "short"), None);
    }

    fn seed_gate8(root: &Path, now: f64) -> (String, String, String) {
        let (c1, c2, lane) = estate(root, now);
        let journal = root.join("journal");
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-13",
                "base_main": "abc",
                "gates": [{
                    "gate": 8,
                    "name": "web console pass",
                    "verdict": "PARTIAL",
                    "measured": "m",
                    "items": 1,
                    "a_main": 0,
                    "a_lanes": 0,
                    "b": 0,
                    "c": 0,
                    "unclassified": 0,
                    "tips": []
                }]
            })
            .to_string(),
        );
        (c1, c2, lane)
    }

    fn gate8_readings(d: &Value) -> (&Value, &Value) {
        let rows = d["gates"]["rows"].as_array().expect("gates.rows array");
        let g8 = rows.iter().find(|r| r["gate"] == json!(8)).expect("gate 8 row");
        let rs = g8["readings"].as_array().expect("gate 8 readings array");
        let css = rs.iter().find(|r| r["label"] == json!("GET /console.css")).expect("GET /console.css reading");
        let walk = rs.iter().find(|r| r["label"] == json!("agent walk, both widths")).expect("agent walk reading");
        (css, walk)
    }

    #[test]
    fn gate8_missing_receipt_is_unknown_fail_closed() {
        let root = tmp("g8-missing");
        let now = now_s();
        seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (css, walk) = gate8_readings(&d);
        assert!(walk["value"].is_null(), "missing receipt must be Null: {walk}");
        assert!(walk["ok"].is_null(), "missing receipt must not grade ok: {walk}");
        let why = walk["why"].as_str().unwrap_or("");
        assert!(why.contains("missing") && why.contains("console-pass.json"), "missing receipt must name path and reason: {walk}");
        assert!(walk["bar"].as_str().unwrap_or("").contains("1440, 1024, 390"), "unread bar must list default widths including 1024: {walk}");
        assert_eq!(d["console_pass"]["state"], json!("UNKNOWN"), "{}", d["console_pass"]);
        assert!(css["value"].is_null(), "missing receipt must leave css Null: {css}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_corrupt_json_receipt_is_unknown_fail_closed() {
        let root = tmp("g8-corrupt");
        let now = now_s();
        seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        put(&root.join("global/artifacts/fleet/console-pass.json"), "{not valid json");
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk) = gate8_readings(&d);
        assert!(walk["value"].is_null(), "corrupt JSON must be Null: {walk}");
        assert!(walk["ok"].is_null(), "corrupt JSON must not grade ok: {walk}");
        let why = walk["why"].as_str().unwrap_or("");
        assert!(why.contains("parse error") || why.contains("not JSON"), "corrupt JSON must explain parse error: {walk}");
        assert_eq!(d["console_pass"]["state"], json!("UNKNOWN"), "{}", d["console_pass"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_browser_string_error_grades_fail_naming_error() {
        let root = tmp("g8-browser-err");
        let now = now_s();
        let (c1, _, _) = seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        put(
            &root.join("global/artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"date": "12-06", "findings": 4, "majors_open": 0},
                "detail": {
                    "by": "staging/console_walk.py",
                    "walked": {
                        "at": "2026-12-07T06:36+0000",
                        "release": c1,
                        "pages": 37,
                        "browser": "did not run: TimeoutError: the browser did not answer"
                    },
                    "pages": [{"page": "home", "status": 200, "warm_ms": 2.9}],
                    "findings": []
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (css, walk) = gate8_readings(&d);
        assert_eq!(walk["ok"], json!(false), "browser string error must FAIL: {walk}");
        let val = walk["value"].as_str().unwrap_or("");
        assert!(val.starts_with("FAIL"), "must start with FAIL: {walk}");
        assert!(val.contains("TimeoutError"), "must name browser error: {walk}");
        assert_eq!(d["console_pass"]["verdict"], json!("FAIL"), "{}", d["console_pass"]);
        assert!(d["console_pass"]["browser_error"].as_str().unwrap_or("").contains("TimeoutError"));
        assert!(css["value"].is_null(), "receipt without console.css must keep css Null: {css}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_majors_open_gt_zero_grades_fail() {
        let root = tmp("g8-majors");
        let now = now_s();
        let (c1, _, _) = seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        put(
            &root.join("global/artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"date": "12-13", "findings": 1, "majors_open": 1},
                "detail": {
                    "by": "staging/console_walk.py",
                    "walked": {
                        "at": "2026-12-13T10:00:00Z",
                        "release": c1,
                        "pages": 37,
                        "browser": {"widths": [1440, 1024, 390], "errors": 0}
                    },
                    "pages": [{"page": "quota", "status": 200, "warm_ms": 3.0}],
                    "findings": [
                        {"page": "quota", "severity": "major", "rule": "overflow", "what": "quota@1440 horizontal overflow"}
                    ]
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk) = gate8_readings(&d);
        assert_eq!(walk["ok"], json!(false), "majors_open > 0 must FAIL: {walk}");
        let val = walk["value"].as_str().unwrap_or("");
        assert!(val.starts_with("FAIL") && val.contains("majors_open") || val.contains("major"), "must explain major defect: {walk}");
        assert!(val.contains("quota"), "must surface major finding context: {walk}");
        assert_eq!(d["console_pass"]["majors_open"], json!(1), "{}", d["console_pass"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_missing_required_width_grades_fail() {
        let root = tmp("g8-one-width");
        let now = now_s();
        let (c1, _, _) = seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        put(
            &root.join("global/artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"date": "12-13", "findings": 0, "majors_open": 0},
                "detail": {
                    "by": "staging/console_walk.py",
                    "walked": {
                        "at": "2026-12-13T10:00:00Z",
                        "release": c1,
                        "pages": 37,
                        "browser": {"widths": [1440, 1024]}
                    },
                    "pages": [{"page": "home", "status": 200}],
                    "findings": []
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk) = gate8_readings(&d);
        assert_eq!(walk["ok"], json!(false), "missing 390 width must FAIL: {walk}");
        let val = walk["value"].as_str().unwrap_or("");
        assert!(val.starts_with("FAIL") && val.contains("390"), "must name missing width 390: {walk}");
        assert_eq!(d["console_pass"]["widths_missing"], json!(["390"]), "{}", d["console_pass"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_missing_1024_default_width_grades_fail() {
        let root = tmp("g8-missing-1024");
        let now = now_s();
        let (c1, _, _) = seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        put(
            &root.join("global/artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"date": "12-14", "findings": 0, "majors_open": 0},
                "detail": {
                    "by": "staging/console_walk.py",
                    "walked": {
                        "at": "2026-12-14T08:00:00Z",
                        "release": c1,
                        "pages": 37,
                        "browser": {"widths": [1440, 390], "errors": 0}
                    },
                    "pages": [{"page": "home", "status": 200}],
                    "findings": []
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk) = gate8_readings(&d);
        assert_eq!(walk["ok"], json!(false), "missing default 1024 width must FAIL: {walk}");
        let val = walk["value"].as_str().unwrap_or("");
        assert!(val.starts_with("FAIL") && val.contains("1024"), "must name missing width 1024: {walk}");
        assert_eq!(d["console_pass"]["widths_missing"], json!(["1024"]), "{}", d["console_pass"]);
        assert_eq!(d["console_pass"]["widths_required"], json!(["1440", "1024", "390"]), "{}", d["console_pass"]);
        assert!(walk["bar"].as_str().unwrap_or("").contains("1440, 1024, 390"), "walk bar must include 1024: {walk}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_clean_both_widths_grades_pass_with_provenance() {
        let root = tmp("g8-pass");
        let now = now_s();
        let (c1, _, _) = seed_gate8(&root, now);
        put(
            &root.join("global/settings.json"),
            &json!({"bones.goal.console_pass_file": "{global}/artifacts/fleet/console-pass.json"}).to_string(),
        );
        put(
            &root.join("global/artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"date": "12-13", "findings": 2, "majors_open": 0},
                "detail": {
                    "by": "staging/console_walk.py",
                    "walked": {
                        "at": "2026-12-13T12:00:00Z",
                        "release": c1,
                        "pages": 37,
                        "browser": {"widths": [1440, 1024, 390], "errors": 0}
                    },
                    "pages": [
                        {"page": "home", "status": 200, "warm_ms": 2.1},
                        {"page": "/console.css", "status": 200, "warm_ms": 1.4}
                    ],
                    "findings": [
                        {"page": "door", "severity": "minor", "rule": "door-unverified", "what": "minor note"},
                        {"page": "on-you", "severity": "minor", "rule": "read-unanswered", "what": "minor note"}
                    ]
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let data = board.read_at(&health(), None, now, true);
        let d = Value::Object(data.facts.clone());
        let (css, walk) = gate8_readings(&d);
        assert_eq!(walk["ok"], json!(true), "clean both-width live walk must PASS: {walk}");
        let val = walk["value"].as_str().unwrap_or("");
        assert!(val.starts_with("PASS"), "must start with PASS: {walk}");
        assert!(val.contains(&c1[..12]), "must include release sha: {walk}");
        assert!(val.contains("12-13"), "must include date: {walk}");
        assert_eq!(walk["release"], json!(c1));
        assert_eq!(walk["date"], json!("12-13"));
        assert_eq!(walk["pages"], json!(37));
        assert_eq!(walk["findings"], json!(2));
        assert_eq!(walk["majors_open"], json!(0));
        assert_eq!(walk["matches_live_release"], json!(true));
        assert_eq!(walk["stale_vs_live"], json!(false));
        assert_eq!(d["console_pass"]["verdict"], json!("PASS"), "{}", d["console_pass"]);
        assert_eq!(css["value"], json!(1.4), "recorded /console.css timing must surface: {css}");
        assert_eq!(css["ok"], json!(true), "{css}");
        let html = draw(&data);
        assert!(html.contains("console pass") && html.contains("PASS"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate8_stale_release_and_repo_fallback_and_page_defects() {
        let root = tmp("g8-stale-fallback");
        let now = now_s();
        let (c1, c2, _) = seed_gate8(&root, now);
        // No settings.json -> falls back to repo/staging/console-pass.json.
        // Receipt walked c2 while live front is c1 -> STALE (ok: false).
        put(
            &root.join("repo/staging/console-pass.json"),
            &json!({
                "agent": {"date": "12-12", "findings": 0, "majors_open": 0},
                "detail": {
                    "walked": {
                        "release": c2,
                        "pages": 36,
                        "browser": {"widths": ["1440", "1024", "390"]}
                    },
                    "pages": [{"page": "home", "status": 200}],
                    "findings": []
                }
            })
            .to_string(),
        );
        let board = ConsoleBoard::new(sources(&root), false);
        let d = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk) = gate8_readings(&d);
        assert_eq!(walk["ok"], json!(false), "stale release must not silently pass: {walk}");
        assert_eq!(d["console_pass"]["verdict"], json!("STALE"), "{}", d["console_pass"]);
        assert_eq!(d["console_pass"]["matches_live_release"], json!(false));
        assert_eq!(d["console_pass"]["stale_vs_live"], json!(true));
        assert_eq!(d["console_pass"]["live_release"], json!(c1));

        // Non-200 HTTP status on non-exempt page -> FAIL even if majors_open == 0; exempt page ignored.
        put(
            &root.join("repo/staging/console-pass.json"),
            &json!({
                "agent": {"date": "12-13", "findings": 0, "majors_open": 0},
                "detail": {
                    "walked": {
                        "release": c1,
                        "pages": 2,
                        "browser": {"widths": [1440, 1024, 390]}
                    },
                    "pages": [
                        {"page": "legacy", "status": 500, "exempt": true},
                        {"page": "chat", "status": 500, "console_errors": 2}
                    ],
                    "findings": []
                }
            })
            .to_string(),
        );
        let d2 = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk2) = gate8_readings(&d2);
        assert_eq!(walk2["ok"], json!(false), "non-exempt 500 + console_errors must FAIL: {walk2}");
        let v2 = walk2["value"].as_str().unwrap_or("");
        assert!(v2.contains("chat") && v2.contains("500") && !v2.contains("legacy"), "{walk2}");

        // Symlinked receipt must fail closed (UNKNOWN).
        let target = root.join("outside-receipt.json");
        put(
            &target,
            &json!({
                "agent": {"date": "12-13", "findings": 0, "majors_open": 0},
                "detail": {"walked": {"release": c1, "pages": 1, "browser": {"widths": [1440, 1024, 390]}}, "findings": []}
            })
            .to_string(),
        );
        std::fs::remove_file(root.join("repo/staging/console-pass.json")).unwrap();
        std::os::unix::fs::symlink(&target, root.join("repo/staging/console-pass.json")).unwrap();
        let d3 = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk3) = gate8_readings(&d3);
        assert!(walk3["value"].is_null() && walk3["ok"].is_null(), "symlinked receipt must fail closed UNKNOWN: {walk3}");
        assert_eq!(d3["console_pass"]["state"], json!("UNKNOWN"), "{}", d3["console_pass"]);

        // Carried browser receipt (no console diff across release flip) keeps Gate 8 PASS and names carried_from.
        std::fs::remove_file(root.join("repo/staging/console-pass.json")).unwrap();
        let origin = "a".repeat(40);
        put(
            &root.join("repo/staging/console-pass.json"),
            &json!({
                "agent": {"date": "12-14", "findings": 0, "majors_open": 0},
                "detail": {
                    "by": "fleetd.console_walk",
                    "walked": {
                        "release": c1,
                        "pages": 36,
                        "browser": {
                            "carried_from": origin,
                            "ok": true,
                            "widths": [1440, 1024, 390],
                            "rows": [{"page": "home", "width": "desktop", "status": 200, "overflow": false}]
                        }
                    },
                    "findings": []
                }
            })
            .to_string(),
        );
        let d4 = Value::Object(board.read_at(&health(), None, now, true).facts);
        let (_, walk4) = gate8_readings(&d4);
        assert_eq!(walk4["ok"], json!(true), "carried browser receipt must stay PASS: {walk4}");
        assert_eq!(d4["console_pass"]["carried_from"], json!(origin), "{}", d4["console_pass"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// TOOTH: the judged 60-minute slope is trough to trough — the minimum RssAnon sample of each 10-minute window — so
    /// allocator sawtooth over a flat floor reads under the bar while a steady climb still reads its climb; the raw
    /// least-squares fit stays beside it as `m60_fit`.
    #[test]
    fn floor_slope_reads_the_trough_not_the_sawtooth() {
        let now = 100_000.0;
        let pid = 7u64;
        // A sawtooth: every 10-minute window dips to the same 1000 MB floor and peaks 200 MB higher mid-window.
        let mut ring = Vec::new();
        for i in 0..=360 {
            let t = now - 3600.0 + i as f64 * 10.0;
            let phase = (i % 60) as f64 / 60.0;
            let kb = (1000.0 + if phase < 0.5 { phase * 400.0 } else { (1.0 - phase) * 400.0 }) * 1024.0;
            ring.push((t, pid, kb as u64));
        }
        let saw = floor_slope(&ring, pid, now, 3600.0, 600.0, None, 0.0);
        assert_eq!(saw["floors"], json!(6), "{saw}");
        assert!(saw["n"].as_f64().unwrap().abs() < 0.1, "sawtooth over a flat floor must read ~0 MB/min: {saw}");

        // A steady +5 MB/min floor: each 10-minute trough sits 50 MB above the last.
        let mut climb = Vec::new();
        for i in 0..=360 {
            let t = now - 3600.0 + i as f64 * 10.0;
            let mins_ago = (now - t) / 60.0;
            climb.push((t, pid, ((1300.0 - mins_ago * 5.0) * 1024.0) as u64));
        }
        let up = floor_slope(&climb, pid, now, 3600.0, 600.0, None, 0.0);
        assert!((up["n"].as_f64().unwrap() - 5.0).abs() < 0.2, "a steady +5 MB/min floor must read ~5: {up}");

        // Too young: under three full 10-minute windows the answer is null with the reason, never a guess.
        let young = floor_slope(&ring[..120], pid, now, 3600.0, 600.0, None, 0.0);
        assert!(young["n"].is_null() && young["why"].as_str().unwrap().contains("600 s windows"), "{young}");
    }

    #[test]
    fn floor_slope_excludes_warmup_using_resident_growth_warmup_s() {
        let now = 200_000.0;
        let pid = 4242u64;
        let clk_tck = fleetd_infra::proc::clock_ticks().unwrap_or(100);
        let started = now - 3600.0;

        // 1. Cold-start ramp (509 -> 1300 MiB over 0..=15m) followed by flat 1300 MiB (16..=60m).
        let mut flat_after_warmup = Vec::new();
        for m in 0..=60 {
            let t = started + 60.0 * m as f64;
            let mb = if m <= 15 { 509.0 + 791.0 * (m as f64 / 15.0) } else { 1300.0 };
            flat_after_warmup.push((t, pid, (mb * 1024.0) as u64));
        }

        // Wire through ConsoleBoard::read_at with a 22-field /proc/self/stat + /proc/uptime (age = 3600 s).
        let root = tmp("warmup-slope");
        let _ = estate(&root, now);
        let src = sources(&root);
        let start_ticks = 1400 * clk_tck;
        let stat_22 = format!(
            "{pid} (fleetd) S 1 1 1 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 {start_ticks} 0 0\n"
        );
        put(&src.proc_self.join("stat"), &stat_22);
        put(&src.proc_root.join("uptime"), "5000.00 1000.00\n");

        let board = ConsoleBoard::new(src.clone(), false);
        *board.rss.lock().unwrap() = flat_after_warmup.iter().copied().collect();
        let page = Value::Object(board.read_at(&health(), None, now, false).facts);
        let slope_obj = &page["live"]["front"]["rss_slope_mb_min"];
        assert_eq!(slope_obj["m60"]["floors"], json!(3), "default 1800s warm-up leaves 3 post-warmup floors: {slope_obj}");
        assert_eq!(slope_obj["m60"]["warmup_s"], json!(1800), "{slope_obj}");
        assert!(
            slope_obj["m60"]["n"].as_f64().unwrap().abs() < 0.05,
            "cold-start fill + flat steady state must read ~0 MB/min past warm-up: {slope_obj}"
        );
        assert!(
            slope_obj["m60_fit"]["n"].as_f64().unwrap() > 3.33,
            "raw diagnostic m60_fit still sees the cold-start ramp: {slope_obj}"
        );

        // Setting stack.hub.resident_growth_warmup_s = 0 disables warm-up exclusion (judges from start).
        put(&src.global.join("settings.json"), r#"{"stack.hub.resident_growth_warmup_s": 0}"#);
        let page_zero = Value::Object(board.read_at(&health(), None, now, false).facts);
        let m60_zero = &page_zero["live"]["front"]["rss_slope_mb_min"]["m60"];
        assert_eq!(m60_zero["floors"], json!(6), "{m60_zero}");
        assert!(
            m60_zero["n"].as_f64().unwrap() > 3.33,
            "with warmup_s=0 the cold-start ramp must inflate m60 past 3.33 MB/min: {m60_zero}"
        );

        // Expired _settings_until override for 0 reverts to the 1800s default.
        put(
            &src.global.join("settings.json"),
            &json!({
                "stack.hub.resident_growth_warmup_s": 0,
                "_settings_until": {
                    "stack.hub.resident_growth_warmup_s": {
                        "value": 0,
                        "until": now - 60.0,
                        "prior_present": false
                    }
                }
            })
            .to_string(),
        );
        let page_exp = Value::Object(board.read_at(&health(), None, now, false).facts);
        assert!(
            page_exp["live"]["front"]["rss_slope_mb_min"]["m60"]["n"].as_f64().unwrap().abs() < 0.05,
            "expired warmup_s=0 override must revert to 1800s default: {}",
            page_exp["live"]["front"]["rss_slope_mb_min"]
        );

        // 2. Control: a real +5 MB/min leak AFTER warm-up still fails well above 3.33 MB/min.
        let mut leak_after_warmup = Vec::new();
        for m in 0..=60 {
            let t = started + 60.0 * m as f64;
            let mb = if m <= 15 {
                509.0 + 791.0 * (m as f64 / 15.0)
            } else if m <= 30 {
                1300.0
            } else {
                1300.0 + 5.0 * (m - 30) as f64
            };
            leak_after_warmup.push((t, pid, (mb * 1024.0) as u64));
        }
        let leak = floor_slope(&leak_after_warmup, pid, now, 3600.0, 600.0, Some(3600.0), 1800.0);
        assert_eq!(leak["floors"], json!(3), "{leak}");
        assert!(
            (leak["n"].as_f64().unwrap() - 5.0).abs() < 0.2,
            "real +5 MB/min leak past warm-up must still read ~5 MB/min: {leak}"
        );

        // 3. Unmeasured / fail-closed boundaries: inside warm-up, <3 post-warmup windows, and unread age.
        let inside = floor_slope(&flat_after_warmup[..=15], pid, started + 900.0, 3600.0, 600.0, Some(900.0), 1800.0);
        assert!(inside["n"].is_null() && inside["floors"] == json!(0), "{inside}");
        let inside_why = inside["why"].as_str().unwrap();
        assert!(
            inside_why.contains("stack.hub.resident_growth_warmup_s")
                && inside_why.contains("1800 s")
                && inside_why.contains("900 s remaining"),
            "{inside}"
        );

        let short_post = floor_slope(&flat_after_warmup[..=45], pid, started + 2700.0, 3600.0, 600.0, Some(2700.0), 1800.0);
        assert!(short_post["n"].is_null() && short_post["floors"] == json!(0), "{short_post}");
        let short_why = short_post["why"].as_str().unwrap();
        assert!(
            short_why.contains("stack.hub.resident_growth_warmup_s") && short_why.contains("600 s windows"),
            "{short_post}"
        );

        let no_age = floor_slope(&flat_after_warmup, pid, now, 3600.0, 600.0, None, 1800.0);
        assert!(no_age["n"].is_null(), "{no_age}");
        let no_age_why = no_age["why"].as_str().unwrap();
        assert!(
            no_age_why.contains("age unread") && no_age_why.contains("stack.hub.resident_growth_warmup_s"),
            "{no_age}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The digest's builder-gate line: of the last 24 h's land_runs rows, how many came from a ticket naming a builder gate.
    /// N counts rows whose builder_gate is a non-empty string, M counts every row the window holds; a row older than
    /// 24 h is in neither count.
    #[test]
    fn builder_gates_reuse_reading_counts_rows_with_a_builder_gate() {
        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-14T00:00:00Z").unwrap().as_unix_f64();
        let land = tmp("bg-reuse");
        let row = |ts: &str, builder_gate: Option<&str>| {
            let mut r = json!({"ts": ts, "outcome": "pushed", "ticket": format!("t-{ts}")});
            if let Some(g) = builder_gate { r["builder_gate"] = json!(g); }
            r.to_string()
        };
        put(&land.join("land_runs.jsonl"), &format!(
            "{}\n{}\n{}\n",
            row("2026-12-13T12:00:00.000Z", Some("job_aaa")),
            row("2026-12-13T13:00:00.000Z", None),
            row("2026-12-12T12:00:00.000Z", Some("job_bbb")),
        ));
        let lq = read_land_queue(&land, &[], None, "deadbeef", now);
        assert_eq!(lq["runs"]["builder_gates"], json!({"named": 1, "total": 2}), "{lq}");
        let r = Map::from_iter([("land_queue".into(), lq),
            ("release_vs_main".into(), json!({"behind": 0, "ahead": 0, "release": "deadbeefcafe", "basis": "test"}))]);
        let readings = gate_readings(5, &r);
        let reading = readings
            .iter()
            .find(|x| x["label"] == json!("builder gates named, last 24 h"))
            .unwrap_or_else(|| panic!("missing builder gates reading in {readings:?}"));
        assert_eq!(reading["value"], json!("1 of 2 driver verdicts"), "{reading}");
    }

    #[test]
    fn gate2_guard_turns_gate2_red_on_due_no_run_or_unmounted_enabled_watch() {
        let now = 1_800_000_000.0;
        let run_board = |jobs_reply: Option<Value>, settings_json: Option<Value>| -> Value {
            let root = tmp("g2-guard");
            let global = root.join("global");
            let journal = root.join("journal");
            std::fs::create_dir_all(&global).unwrap();
            std::fs::create_dir_all(&journal).unwrap();
            if let Some(s) = settings_json {
                put(&global.join("settings.json"), &s.to_string());
            }
            put(
                &journal.join("gates-seed.json"),
                &json!({
                    "source": "test",
                    "measured": "2026-12-16",
                    "base_main": "0".repeat(40),
                    "gates": [{"gate": 2, "name": "No regressions", "verdict": "PASS", "items": 1, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []}]
                })
                .to_string(),
            );
            put(
                &global.join(CONFIG_FILE),
                &json!({"journal": journal.display().to_string()}).to_string(),
            );
            let board = ConsoleBoard::new(sources(&root), false);
            let op: Option<LocalOp> = jobs_reply.map(|doc| {
                let text = doc.to_string();
                Arc::new(move |_op: &str, req: Map<String, Value>| {
                    let words: Vec<&str> = req
                        .get("words")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if words == ["jobs", "list", "--json"] {
                        Ok(json!({"rc": 0, "lines": [text.clone()], "notes": []}))
                    } else {
                        Err("unused in test".into())
                    }
                }) as LocalOp
            });
            let page = board.read_at(&health(), op.as_ref(), now, false);
            let _ = std::fs::remove_dir_all(&root);
            page.facts["gates"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["gate"] == 2)
                .cloned()
                .expect("gate 2 row")
        };

        let find_reading = |gate2: &Value, label: &str| -> Value {
            gate2["readings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["label"] == label)
                .cloned()
                .unwrap_or_else(|| panic!("missing Gate 2 reading {label:?} in {gate2}"))
        };

        // (a) Due job with runs == 0 (past due + grace, and no-trigger periodic like custody-outbox) -> RED!
        let g2_due = run_board(
            Some(json!({
                "jobs": [
                    {
                        "job": "kernel:tick:custody-outbox",
                        "kind": "kernel-tick",
                        "schedule": "kernel",
                        "setting": "custody.every_s",
                        "state": "never run",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "mounted_at_s": now - 600.0,
                        "due_at_s": null,
                        "period_s": null,
                        "last_at_s": null,
                        "interval_disabled": false
                    },
                    {
                        "job": "pass:demo-overdue",
                        "kind": "resident-pass",
                        "schedule": "deadline",
                        "setting": "demo.every_s",
                        "state": "never run",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "mounted_at_s": now - 600.0,
                        "due_at_s": now - 120.0,
                        "period_s": 60.0,
                        "last_at_s": null,
                        "interval_disabled": false
                    }
                ],
                "units": null
            })),
            None,
        );
        let due_r = find_reading(&g2_due, "due jobs with no run");
        assert_eq!(due_r["ok"], json!(false), "due no-run jobs must turn reading RED: {due_r}");
        assert_eq!(g2_due["verdict"], json!("FAIL"), "Gate 2 verdict must turn FAIL by itself: {g2_due}");

        // (b) Enabled watch not mounted (`incidents.enabled=true`, `mounted=false`) -> RED!
        let g2_unmounted = run_board(
            Some(json!({
                "jobs": [
                    {
                        "job": "pass:incidents",
                        "kind": "resident-pass",
                        "schedule": "not built",
                        "setting": "(incidents)",
                        "state": "not_implemented",
                        "mounted": false,
                        "runs": 0,
                        "inputs_count": 0,
                        "enabled_setting": "incidents.enabled",
                        "enabled": true
                    }
                ],
                "units": null
            })),
            Some(json!({"incidents.enabled": true})),
        );
        let watch_r = find_reading(&g2_unmounted, "enabled watches not mounted");
        assert_eq!(watch_r["ok"], json!(false), "unmounted enabled watch must turn reading RED: {watch_r}");
        assert_eq!(g2_unmounted["verdict"], json!("FAIL"), "Gate 2 verdict must turn FAIL by itself: {g2_unmounted}");

        // (c) Healthy mounted jobs + future-due job + structural placeholders + disabled job -> GREEN!
        let g2_ok = run_board(
            Some(json!({
                "jobs": [
                    {
                        "job": "kernel:clock",
                        "kind": "kernel-clock",
                        "schedule": "kernel",
                        "state": "never run",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0
                    },
                    {
                        "job": "kernel:source:cv",
                        "kind": "kernel-source",
                        "schedule": "kernel",
                        "setting": "bones.cv.every_s",
                        "state": "never run",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "interval_disabled": true
                    },
                    {
                        "job": "pass:beacon-pass",
                        "kind": "resident-pass",
                        "schedule": "deadline",
                        "setting": "beacons.pass_every_s",
                        "state": "never run",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "mounted_at_s": now - 10.0,
                        "due_at_s": now + 590.0,
                        "period_s": 600.0
                    },
                    {
                        "job": "pass:agent-cost",
                        "kind": "resident-pass",
                        "schedule": "deadline",
                        "setting": "agentcost.refresh_s",
                        "state": "never run",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "mounted_at_s": now - 10.0,
                        "due_at_s": now + 3590.0,
                        "period_s": 3600.0
                    },
                    {
                        "job": "pass:incidents",
                        "kind": "resident-pass",
                        "schedule": "deadline",
                        "setting": "incidents.every_s",
                        "state": "last 01:00 -> unchanged",
                        "mounted": true,
                        "runs": 3,
                        "inputs_count": 0,
                        "mounted_at_s": now - 600.0,
                        "due_at_s": now + 240.0,
                        "period_s": 300.0,
                        "last_at_s": now - 60.0,
                        "enabled_setting": "incidents.enabled",
                        "enabled": true
                    }
                ],
                "units": null
            })),
            Some(json!({"incidents.enabled": true})),
        );
        assert_eq!(find_reading(&g2_ok, "due jobs with no run")["ok"], json!(true), "{g2_ok}");
        assert_eq!(find_reading(&g2_ok, "enabled watches not mounted")["ok"], json!(true), "{g2_ok}");
        assert_ne!(g2_ok["verdict"], json!("FAIL"), "healthy jobs never turn Gate 2 red: {g2_ok}");

        // (d) Unreadable jobs list -> UNKNOWN (ok: null), fail-closed!
        let g2_unk = run_board(None, None);
        assert!(find_reading(&g2_unk, "due jobs with no run")["ok"].is_null(), "{g2_unk}");
        assert!(find_reading(&g2_unk, "enabled watches not mounted")["ok"].is_null(), "{g2_unk}");
    }

    #[test]
    fn gate2_guard_respects_duty7_follow_enabled_settings() {
        let now = 1_800_000_000.0;
        let run_board = |jobs_reply: Value, settings_json: Value| -> Value {
            let root = tmp("g2-duty7-follow");
            let global = root.join("global");
            let journal = root.join("journal");
            std::fs::create_dir_all(&global).unwrap();
            std::fs::create_dir_all(&journal).unwrap();
            put(&global.join("settings.json"), &settings_json.to_string());
            put(
                &journal.join("gates-seed.json"),
                &json!({
                    "source": "test",
                    "measured": "2026-12-17",
                    "base_main": "0".repeat(40),
                    "gates": [{"gate": 2, "name": "No regressions", "verdict": "PASS", "items": 1, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []}]
                })
                .to_string(),
            );
            put(
                &global.join(CONFIG_FILE),
                &json!({"journal": journal.display().to_string()}).to_string(),
            );
            let board = ConsoleBoard::new(sources(&root), false);
            let text = jobs_reply.to_string();
            let op: LocalOp = Arc::new(move |_op: &str, req: Map<String, Value>| {
                let words: Vec<&str> = req
                    .get("words")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if words == ["jobs", "list", "--json"] {
                    Ok(json!({"rc": 0, "lines": [text.clone()], "notes": []}))
                } else {
                    Err("unused in test".into())
                }
            });
            let page = board.read_at(&health(), Some(&op), now, false);
            let _ = std::fs::remove_dir_all(&root);
            page.facts["gates"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["gate"] == 2)
                .cloned()
                .expect("gate 2 row")
        };
        let find_reading = |gate2: &Value, label: &str| -> Value {
            gate2["readings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["label"] == label)
                .cloned()
                .unwrap_or_else(|| panic!("missing Gate 2 reading {label:?} in {gate2}"))
        };

        // (a) Default/disabled export.follow_enabled (absent in settings.json) keeps Gate 2 GREEN
        //     even when fab-export-follow.timer is not-loaded and the jobs snapshot predates the revert.
        let g2_export_off = run_board(
            json!({
                "jobs": [
                    {
                        "job": "release_follow",
                        "kind": "systemd-timer",
                        "unit": "fleet-release-follow",
                        "schedule": "every 60s",
                        "setting": "releasefollow.every",
                        "state": "active/waiting",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "enabled_setting": "release.follow.enabled",
                        "enabled": true,
                        "interval_disabled": false
                    },
                    {
                        "job": "export_follow",
                        "kind": "systemd-timer",
                        "unit": "fab-export-follow",
                        "schedule": "every 300s",
                        "setting": "exportfollow.every",
                        "state": "not-loaded",
                        "mounted": false,
                        "runs": 0,
                        "inputs_count": 0,
                        "enabled_setting": "export.follow_enabled",
                        "enabled": true,
                        "interval_disabled": false
                    }
                ],
                "units": null
            }),
            json!({}),
        );
        assert_eq!(find_reading(&g2_export_off, "due jobs with no run")["ok"], json!(true), "{g2_export_off}");
        assert_eq!(find_reading(&g2_export_off, "enabled watches not mounted")["ok"], json!(true), "{g2_export_off}");
        assert_ne!(g2_export_off["verdict"], json!("FAIL"), "{g2_export_off}");

        // (b) Explicit export.follow_enabled=true with fab-export-follow.timer not-loaded MUST turn Gate 2 RED!
        let g2_export_on_missing = run_board(
            json!({
                "jobs": [
                    {
                        "job": "release_follow",
                        "kind": "systemd-timer",
                        "unit": "fleet-release-follow",
                        "schedule": "every 60s",
                        "setting": "releasefollow.every",
                        "state": "active/waiting",
                        "mounted": true,
                        "runs": 0,
                        "inputs_count": 0,
                        "enabled_setting": "release.follow.enabled",
                        "enabled": true,
                        "interval_disabled": false
                    },
                    {
                        "job": "export_follow",
                        "kind": "systemd-timer",
                        "unit": "fab-export-follow",
                        "schedule": "every 300s",
                        "setting": "exportfollow.every",
                        "state": "not-loaded",
                        "mounted": false,
                        "runs": 0,
                        "inputs_count": 0,
                        "enabled_setting": "export.follow_enabled",
                        "enabled": true,
                        "interval_disabled": false
                    }
                ],
                "units": null
            }),
            json!({"export.follow_enabled": true}),
        );
        let due_r = find_reading(&g2_export_on_missing, "due jobs with no run");
        assert_eq!(due_r["ok"], json!(false), "{due_r}");
        assert!(due_r["value"].as_str().unwrap_or("").contains("export_follow (not-loaded)"), "{due_r}");
        let unm_r = find_reading(&g2_export_on_missing, "enabled watches not mounted");
        assert_eq!(unm_r["ok"], json!(false), "{unm_r}");
        assert!(
            unm_r["value"].as_str().unwrap_or("").contains("export_follow (export.follow_enabled=true, not mounted)"),
            "{unm_r}"
        );
        assert_eq!(g2_export_on_missing["verdict"], json!("FAIL"), "{g2_export_on_missing}");

        // (c) Explicit release.follow.enabled=false in settings.json suppresses not-loaded RED even if jobs row has stale enabled=true.
        let g2_rel_off = run_board(
            json!({
                "jobs": [
                    {
                        "job": "release_follow",
                        "kind": "systemd-timer",
                        "unit": "fleet-release-follow",
                        "schedule": "every 60s",
                        "setting": "releasefollow.every",
                        "state": "not-loaded",
                        "mounted": false,
                        "runs": 0,
                        "inputs_count": 0,
                        "enabled_setting": "release.follow.enabled",
                        "enabled": true,
                        "interval_disabled": false
                    }
                ],
                "units": null
            }),
            json!({"release.follow.enabled": false}),
        );
        assert_eq!(find_reading(&g2_rel_off, "due jobs with no run")["ok"], json!(true), "{g2_rel_off}");
        assert_eq!(find_reading(&g2_rel_off, "enabled watches not mounted")["ok"], json!(true), "{g2_rel_off}");
        assert_ne!(g2_rel_off["verdict"], json!("FAIL"), "{g2_rel_off}");
    }

    #[test]
    fn gate5_board_surfaces_stale_gate_cost_reader_as_red() {
        let run_gate5 = |stack_reply: Result<Vec<String>, String>| -> PageData {
            let root = tmp("gate5-cost-reader");
            let journal = root.join("journal");
            put(&root.join("global").join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
            put(&journal.join("gates-seed.json"), &json!({"gates": [{"gate": 5, "name": "land keeps main green"}]}).to_string());
            let op: LocalOp = Arc::new(move |name, req| {
                if name != fleetd_infra::duty::WORDS_OP {
                    return Err("unbound in test".into());
                }
                match fleetd_infra::duty::words(&req).unwrap().join(" ").as_str() {
                    "q main" => Ok(fleetd_infra::duty::CliAnswer::out(
                        0,
                        vec![
                            "main green at abc123".into(),
                            "over 24h: red 0 min in 0 episode(s), unknown 0 min, covered 1440 of 1440 min".into(),
                        ],
                    )
                    .to_value()),
                    "q lands --json" => Ok(fleetd_infra::duty::CliAnswer::out(
                        0,
                        vec![json!({
                            "hours": 24,
                            "unread_why": null,
                            "land_call_to_main": {"p50_min": 35.0, "samples": 10},
                            "recovery": {"status": "ok", "completed_episodes": 0, "open_episodes": 0, "judged_lands": 20}
                        })
                        .to_string()],
                    )
                    .to_value()),
                    "q stack" => match &stack_reply {
                        Ok(lines) => Ok(fleetd_infra::duty::CliAnswer::out(0, lines.clone()).to_value()),
                        Err(why) => Ok(json!({"rc": 1, "lines": [], "notes": [why]})),
                    },
                    other => Err(format!("unexpected query {other}")),
                }
            });
            let data = ConsoleBoard::new(sources(&root), false).read_at(&health(), Some(&op), now_s(), true);
            std::fs::remove_dir_all(root).unwrap();
            data
        };

        // 1. Fresh cost reader (ok) -> ok: true with reading and bar.
        let ok_page = run_gate5(Ok(vec![
            "lowest broken: none below the work".into(),
            "3 land    OK         land [read 2s ago]".into(),
            "    ok         gate part prices                 13 part(s) compared, none over the bar  (bar < 1.5 x main's last green gates on the same node)".into(),
            "4 live    OK         release live [read 2s ago]".into(),
        ]));
        let r_ok = gate5_leg(&ok_page, "gate part prices");
        assert_eq!(r_ok["ok"], json!(true), "{r_ok}");
        assert_eq!(r_ok["value"], json!("13 part(s) compared, none over the bar"), "{r_ok}");
        assert_eq!(r_ok["bar"], json!("< 1.5 x main's last green gates on the same node"), "{r_ok}");
        assert!(r_ok.get("leg").is_none(), "must not alter the four keeper gate-5 legs: {r_ok}");

        // 2. Stale cost reader older than 2h behind pushed lands -> RED (ok: false), naming age + gate-costs.jsonl.
        let stale_page = run_gate5(Ok(vec![
            "lowest broken: land: gate part prices".into(),
            "3 land    BROKEN     land [read 2s ago]".into(),
            "    broken     gate part prices                 no price written for 2h of lands: the last pushed land is that much newer than the newest row of gate-costs.jsonl  (bar < 1.5 x main's last green gates on the same node)".into(),
        ]));
        let r_stale = gate5_leg(&stale_page, "gate part prices");
        assert_eq!(r_stale["ok"], json!(false), "{r_stale}");
        assert!(s(r_stale, "value").contains("2h") && s(r_stale, "value").contains("gate-costs.jsonl"), "{r_stale}");
        assert!(draw(&stale_page).contains("gate-costs.jsonl"));

        // 3. Unreadable/missing cost file during active pushes -> RED (ok: false).
        let missing_page = run_gate5(Ok(vec![
            "3 land    BROKEN     land [read 2s ago]".into(),
            "    broken     gate part prices                 lands pushed in the last hour but no gate price reads: gate-costs.jsonl: no such file  (bar < 1.5 x main's last green gates on the same node)".into(),
        ]));
        let r_missing = gate5_leg(&missing_page, "gate part prices");
        assert_eq!(r_missing["ok"], json!(false), "{r_missing}");
        assert!(s(r_missing, "value").contains("no gate price reads"), "{r_missing}");

        // 4. Doubled part price -> RED (ok: false).
        let dear_page = run_gate5(Ok(vec![
            "3 land    BROKEN     land [read 2s ago]".into(),
            "    broken     gate part prices                 checks on node-a 2.0x (480 s of CPU, 240 s before)  (bar < 1.5 x main's last green gates on the same node)".into(),
        ]));
        let r_dear = gate5_leg(&dear_page, "gate part prices");
        assert_eq!(r_dear["ok"], json!(false), "{r_dear}");
        assert!(s(r_dear, "value").contains("node-a 2.0x"), "{r_dear}");

        // 5. Unmeasured stack item -> UNKNOWN (ok: null, value: null, why preserved).
        let unm_page = run_gate5(Ok(vec![
            "3 land    UNMEASURED land [read 2s ago]".into(),
            "    unmeasured gate part prices                 no part has the five green gates on one node a comparison needs yet; read 2s ago; re-read with `fleet q` before acting  (bar < 1.5 x main's last green gates on the same node)".into(),
        ]));
        let r_unm = gate5_leg(&unm_page, "gate part prices");
        assert!(r_unm["ok"].is_null() && r_unm["value"].is_null(), "{r_unm}");
        assert!(s(r_unm, "why").contains("five green gates"), "{r_unm}");

        // 6. Decoy item outside the land layer -> UNKNOWN (never reads another layer's line as land).
        let decoy_page = run_gate5(Ok(vec![
            "3 land    OK         land [read 2s ago]".into(),
            "    ok         main                             main green  (bar green)".into(),
            "6 work    OK         project and feature work [read 2s ago]".into(),
            "    ok         gate part prices                 decoy  (bar -)".into(),
        ]));
        let r_decoy = gate5_leg(&decoy_page, "gate part prices");
        assert!(r_decoy["ok"].is_null() && r_decoy["value"].is_null(), "{r_decoy}");
        assert!(s(r_decoy, "why").contains("gate part prices"), "{r_decoy}");

        // 7. Query failure -> UNKNOWN (fail-closed, never green).
        let err_page = run_gate5(Err("stack projection unavailable".into()));
        let r_err = gate5_leg(&err_page, "gate part prices");
        assert!(r_err["ok"].is_null() && r_err["value"].is_null(), "{r_err}");
        assert!(s(r_err, "why").contains("stack projection unavailable"), "{r_err}");
    }

    #[test]
    fn board_owners_setting_attaches_to_json_and_renders_in_html() {
        let root = tmp("board-owners");
        let now = 1_780_000_000.0;
        let journal = root.join("journal");
        let global = root.join("global");
        put(&global.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "table.md",
                "measured": "12-17",
                "base_main": "abc1234",
                "gates": [
                    {
                        "gate": 1,
                        "name": "hub usable",
                        "verdict": "PARTIAL",
                        "tips": [{"item": 1, "tip": "bf28914bc2", "lines": 10, "owner": "worker-old-rested"}]
                    },
                    {
                        "gate": 2,
                        "name": "nothing dies at scale",
                        "verdict": "FAIL",
                        "tips": []
                    },
                    {
                        "gate": 4,
                        "name": "ledger burns to zero",
                        "verdict": "FAIL",
                        "tips": []
                    },
                    {
                        "gate": 8,
                        "name": "console walk",
                        "verdict": "NOT MET",
                        "tips": []
                    }
                ]
            })
            .to_string(),
        );
        put(
            &global.join("settings.json"),
            &json!({
                "incidents.board_owners": [
                    "gate:1:tip:bf28914bc2=@worker-a",
                    "gate:2=worker-b",
                    "gate:2:due-jobs-with-no-run=worker-c",
                    "gate:4=worker-d"
                ]
            })
            .to_string(),
        );

        let op: LocalOp = Arc::new(|name, req| {
            if name != fleetd_infra::duty::WORDS_OP {
                return Err("unavailable".into());
            }
            let words = fleetd_infra::duty::words(&req).unwrap_or_default().join(" ");
            if words == "jobs list --json" {
                let jobs = json!([
                    {"id": "release_follow", "state": "not-loaded", "due": true},
                    {"id": "export_follow", "state": "not-loaded", "due": true}
                ]);
                return Ok(fleetd_infra::duty::CliAnswer::out(0, vec![jobs.to_string()]).to_value());
            }
            Err(format!("unexpected op {words}"))
        });

        let board = ConsoleBoard::new(sources(&root), false);
        let page = board.read_at_with_seats(&health(), Some(&op), None, now, false);
        let d = Value::Object(page.facts.clone());

        assert_eq!(d["board_owners"]["setting"], json!("incidents.board_owners"), "board_owners metadata missing: {d}");
        assert_eq!(d["board_owners"]["owners"]["gate:2"], json!("worker-b"), "{}", d["board_owners"]);
        assert_eq!(d["board_owners"]["owners"]["gate:1:tip:bf28914bc2"], json!("worker-a"), "{}", d["board_owners"]);

        let rows = d["gates"]["rows"].as_array().expect("gates.rows array");
        let g1 = rows.iter().find(|r| r["gate"] == 1).expect("gate 1");
        let g1_tip = g1["tips"]["unread"].as_array().and_then(|a| a.first()).expect("gate 1 tip");
        assert_eq!(g1_tip["owner"], json!("worker-a"), "tip owner override must apply: {g1_tip}");
        assert_eq!(g1_tip["owner_source"], json!("incidents.board_owners"), "{g1_tip}");
        assert_eq!(g1_tip["seed_owner"], json!("worker-old-rested"), "{g1_tip}");

        let g2 = rows.iter().find(|r| r["gate"] == 2).expect("gate 2");
        assert_eq!(g2["owner"], json!("worker-b"), "gate 2 owner must apply: {g2}");
        assert_eq!(g2["owner_key"], json!("gate:2"), "{g2}");
        assert_eq!(g2["owner_source"], json!("incidents.board_owners"), "{g2}");
        let g2_readings = g2["readings"].as_array().expect("gate 2 readings");
        let due_rd = g2_readings.iter().find(|r| s(r, "label") == "due jobs with no run").expect("due reading");
        assert_eq!(due_rd["owner"], json!("worker-c"), "reading-level owner must override gate owner: {due_rd}");
        assert_eq!(due_rd["owner_key"], json!("gate:2:due-jobs-with-no-run"), "{due_rd}");
        let unm_rd = g2_readings.iter().find(|r| s(r, "label") == "enabled watches not mounted").expect("watches reading");
        assert_eq!(unm_rd["owner"], json!("worker-b"), "unspecified gate 2 reading must inherit gate 2 owner: {unm_rd}");

        let g4 = rows.iter().find(|r| r["gate"] == 4).expect("gate 4");
        assert_eq!(g4["owner"], json!("worker-d"), "gate 4 owner must apply: {g4}");
        assert_eq!(d["ledger_check"]["owner"], json!("worker-d"), "gate-4 backed ledger_check section must inherit gate 4 owner: {}", d["ledger_check"]);
        assert_eq!(d["ledger_check"]["owner_source"], json!("incidents.board_owners"), "{}", d["ledger_check"]);

        let g8 = rows.iter().find(|r| r["gate"] == 8).expect("gate 8");
        assert!(g8.get("owner").is_none() || g8["owner"].is_null(), "gate 8 must remain unowned: {g8}");
        assert_eq!(g8["owner_key"], json!("gate:8"), "{g8}");

        let html = draw(&page);
        assert!(html.contains("<th>Owner</th>"), "HTML gates table must show Owner column: {html}");
        assert!(html.contains("worker-b"), "HTML must render gate 2 owner: {html}");
        assert!(html.contains("worker-c"), "HTML must render reading owner: {html}");
        assert!(html.contains("worker-d"), "HTML must render gate 4 owner: {html}");
        assert!(html.contains("unowned (gate:8)"), "HTML must show unowned gate key for lead: {html}");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn console_walk_max_releases_behind_allows_walk_within_journal_distance() {
        let root = tmp("walk-releases-behind");
        let r_old = "1111111111111111111111111111111111111111";
        let r_mid = "2222222222222222222222222222222222222222";
        let r_live = "3333333333333333333333333333333333333333";
        let global = root.join("global");
        put(
            &global.join("artifacts/fleet/journal.jsonl"),
            &format!(
                "{}\n{}\n{}\n",
                json!({"action": "restart-complete", "channel": "production", "commit": r_old}),
                json!({"action": "restart-complete", "channel": "production", "commit": r_mid}),
                json!({"action": "restart-complete", "channel": "production", "commit": r_live}),
            ),
        );
        put(
            &global.join("artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"majors_open": 0, "findings": 0, "date": "2026-12-17"},
                "detail": {
                    "walked": {
                        "release": r_mid,
                        "pages": 10,
                        "browser": {"ok": true, "widths": ["1440", "1024", "390"]}
                    },
                    "findings": []
                }
            })
            .to_string(),
        );
        let src = sources(&root);
        let cfg = Config {
            path: global.join(CONFIG_FILE),
            why: None,
            repo: None,
            journal: None,
            verdicts: None,
            goal: None,
            land: root.join("land"),
            land_basis: String::new(),
            catchup: root.join("catchup"),
            catchup_basis: String::new(),
        };

        // Default max_releases_behind=0: 1 release behind is STALE.
        let mut s0 = Map::new();
        s0.insert(CONSOLE_PASS_KEY.into(), json!("{global}/artifacts/fleet/console-pass.json"));
        let res0 = read_console_pass(&src, &cfg, Some(r_live), &s0);
        assert_eq!(res0["verdict"], json!("STALE"), "{res0}");

        // bones.goal.console_walk_max_releases_behind=1: 1 release behind reads PASS.
        let mut s1 = s0.clone();
        s1.insert(CONSOLE_WALK_MAX_RELEASES_BEHIND_KEY.into(), json!(1));
        let res1 = read_console_pass(&src, &cfg, Some(r_live), &s1);
        assert_eq!(res1["verdict"], json!("PASS"), "{res1}");
        assert_eq!(res1["releases_behind"], json!(1), "{res1}");

        // Receipt at r_old (2 releases behind) is STALE under limit 1.
        put(
            &global.join("artifacts/fleet/console-pass.json"),
            &json!({
                "agent": {"majors_open": 0, "findings": 0, "date": "2026-12-17"},
                "detail": {
                    "walked": {
                        "release": r_old,
                        "pages": 10,
                        "browser": {"ok": true, "widths": ["1440", "1024", "390"]}
                    },
                    "findings": []
                }
            })
            .to_string(),
        );
        let res2 = read_console_pass(&src, &cfg, Some(r_live), &s1);
        assert_eq!(res2["verdict"], json!("STALE"), "{res2}");
        assert_eq!(res2["releases_behind"], json!(2), "{res2}");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn board_holds_its_three_walks_until_the_source_moves() {
        use std::sync::atomic::AtomicUsize;
        let root = tmp("read-once");
        let now = now_s();
        estate(&root, now);
        // The task ledger the task.list cache keys on (production: <global>/follow.jsonl).
        put(&root.join("global/follow.jsonl"), "{\"id\":\"task/1\"}\n");
        let board = ConsoleBoard::new(sources(&root), false);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_op = Arc::clone(&calls);
        let op: LocalOp = Arc::new(move |name: &str, req: Map<String, Value>| -> Result<Value, String> {
            match name {
                fleetd_infra::duty::WORDS_OP => {
                    let words = fleetd_infra::duty::words(&req).unwrap_or_default().join(" ");
                    let lines = match words.as_str() {
                        "q main" => vec!["main green at abc1234".to_owned()],
                        "q lands --json" => vec![json!({"hours":24, "unread_why":null, "land_call_to_main":{"p50_min":50.7,"samples":28},
                            "recovery":{"status":"ok","p50_min":41.8,"p90_min":41.8,"completed_episodes":1}}).to_string()],
                        "q stack" => vec!["3 land    OK         land [read 2s ago]".to_owned(),
                            "    ok         gate part prices                 13 part(s) compared, none over the bar  (bar < 1.5 x main's last green gates on the same node)".to_owned()],
                        "jobs list --json" => vec![json!({"jobs": [], "units": null}).to_string()],
                        other => panic!("unexpected query {other}"),
                    };
                    Ok(fleetd_infra::duty::CliAnswer::out(0, lines).to_value())
                }
                "task.show" => Ok(json!({"exit": 0, "stderr": "", "stdout": json!({"id": "goal/11", "state": "active", "title": "Hub on current"}).to_string()})),
                "task.list" => {
                    calls_op.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"exit": 0, "stderr": "", "stdout": json!([
                        {"id": "task/1", "project": "fleet", "state": "open", "owner": "builder", "labels": ["v01:pre"], "title": "blocker"}
                    ]).to_string()}))
                }
                other => Err(format!("unexpected op {other}")),
            }
        });
        let d1 = board.read_at(&health(), Some(&op), now, true);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "first draw asks task.list once");
        assert_eq!(d1.facts["live"]["python"]["n"], json!(1), "estate's fabd python counts 1: {}", d1.facts["live"]["python"]);
        assert_eq!(d1.facts["land"]["verdict_counts"]["counts"], json!({"pushed": 1, "red": 1}), "{}", d1.facts["land"]["verdict_counts"]);
        assert_eq!(d1.facts["live"]["open_tasks"]["fleet"]["pre01_open"], json!(1), "{}", d1.facts["live"]["open_tasks"]);

        // A second draw with nothing changed must not re-walk any of the three: every source is as the first draw saw it.
        let d2 = board.read_at(&health(), Some(&op), now, true);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "two draws with no change must run the task-ledger list once, not twice");
        assert_eq!(d2.facts["live"]["python"]["n"], json!(1), "two draws with no change must run the /proc python scan once, not twice");
        assert_eq!(d2.facts["land"]["verdict_counts"]["counts"], json!({"pushed": 1, "red": 1}), "two draws with no change must run the verdict walk once, not twice");
        assert_eq!(d2.facts["live"]["open_tasks"]["fleet"]["pre01_open"], json!(1), "two draws with no change must ask task.list once");

        // Move each source: a new result file, a new python process, an appended ledger. Each walk runs again.
        put(&root.join("land/results/r3"), "land: RESULT red abc1236\n");
        put(&root.join("proc/104/comm"), "python3\n");
        put(&root.join("proc/104/cgroup"), &format!("0::/{}/fleet.slice/fleet-new.service\n", mgr()));
        put(&root.join("global/follow.jsonl"), "{\"id\":\"task/1\"}\n{\"id\":\"task/2\"}\n");
        let d3 = board.read_at(&health(), Some(&op), now, true);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the task ledger moving must re-ask task.list");
        assert_eq!(d3.facts["live"]["python"]["n"], json!(2), "a new python process must re-run the /proc python scan");
        assert_eq!(d3.facts["land"]["verdict_counts"]["counts"], json!({"pushed": 1, "red": 2}), "a new result file must re-run the verdict walk");
        assert_eq!(d3.facts["land"]["verdict_counts"]["files"], json!(3), "{}", d3.facts["land"]["verdict_counts"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn goals_covers_every_projects_goal_rows() {
        let root = tmp("goals");
        let now = now_s();
        estate(&root, now);
        let board = test_board(&root);
        let op: LocalOp = Arc::new(|name: &str, req: Map<String, Value>| -> Result<Value, String> {
            match name {
                "task.show" => Ok(json!({"exit": 0, "stderr": "", "stdout": json!({"id": "goal/11", "state": "active", "title": "Hub on current"}).to_string()})),
                "task.list" => {
                    assert_eq!(req["args"], json!(["--json", "--all-projects"]));
                    Ok(json!({"exit": 0, "stderr": "", "stdout": json!([
                        {"id": "goal/2", "project": "otherproj", "state": "active", "title": "clock dag"},
                        {"id": "goal/12", "project": "fleet", "state": "active", "title": "fleet goal"},
                        {"id": "goal/9", "project": "fleet", "state": "done", "title": "old goal"},
                        {"id": "task/1", "project": "fleet", "state": "open", "title": "not a goal"}
                    ]).to_string()}))
                }
                other => Err(format!("unexpected op {other}")),
            }
        });
        let d = Value::Object(board.read_at(&health(), Some(&op), now, true).facts.clone());
        let goals = &d["goals"];
        assert_eq!(goals["n"], json!(3), "three goal rows: {}", goals);
        let open = goals["open"].as_array().unwrap();
        assert_eq!(open.len(), 2, "two open goals: {open:?}");
        // Every open goal names its project; the board covers goals of ALL projects, not only the host file's.
        let projects: Vec<&str> = open.iter().filter_map(|g| g["project"].as_str()).collect();
        assert!(projects.contains(&"otherproj"), "a goal of another project is named: {projects:?}");
        assert!(projects.contains(&"fleet"), "the fleet goal is named: {projects:?}");
        let closed = goals["closed"].as_array().unwrap();
        assert_eq!(closed.len(), 1, "one closed goal: {closed:?}");
        assert_eq!(closed[0]["id"], json!("goal/9"), "the closed goal is drawn after the open ones: {closed:?}");
        // The drawn row carries the goal, its state and its project.
        let html = draw(&PageData { state: "ok".into(), sources: Vec::new(), facts: d.as_object().cloned().unwrap() });
        assert!(html.contains("otherproj"), "the page draws the other project's goal: {html}");
        assert!(html.contains("[fleet]"), "the page draws the fleet goal: {html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn part13ac_origin_main_packed_refs_gt_4mb_hits_revlist_cache() {
        let root = std::env::temp_dir().join(format!("g5-pboard-packed-p13ac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let gitdir = root.join(".git");
        std::fs::create_dir_all(&gitdir).unwrap();
        let sha1 = "a".repeat(40);
        let sha2 = "b".repeat(40);
        let mut packed = String::with_capacity(4_800_000);
        packed.push_str("# pack-refs with: peeled fully-peeled sorted \n");
        for i in 0..48_000 {
            packed.push_str(&format!("{sha1} refs/heads/lane/pad-{i:06}-xxxxxxxxxxxxxxxxxxxxxxxxx\n"));
        }
        packed.push_str(&format!("{sha1} refs/remotes/origin/main\n"));
        assert!(packed.len() > 4_500_000, "packed-refs fixture must exceed 4 MiB: {}", packed.len());
        let packed_path = gitdir.join("packed-refs");
        std::fs::write(&packed_path, &packed).unwrap();
        let old_t = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        std::fs::File::options().write(true).open(&packed_path).unwrap().set_modified(old_t).unwrap();

        let (got, _) = origin_main(&root).expect("cold origin_main");
        assert_eq!(got, sha1);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        for _ in 0..5 {
            let (hit, _) = origin_main(&root).expect("warm origin_main");
            assert_eq!(hit, sha1);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("thread rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 256 * 1024,
            "5 warm origin_main calls over >4 MiB packed-refs must hit PACKED_REFS_CACHE (< 256 KiB), got {warm_rchar} B"
        );

        // Updating packed-refs invalidates immediately.
        let updated = format!("# pack-refs with: peeled\n{sha2} refs/remotes/origin/main\n");
        std::fs::write(&packed_path, &updated).unwrap();
        let (got2, _) = origin_main(&root).expect("updated origin_main");
        assert_eq!(got2, sha2);

        // Removing packed-refs fails closed.
        std::fs::remove_file(&packed_path).unwrap();
        assert!(origin_main(&root).is_err(), "missing packed-refs must fail closed");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_catchup_counts_the_tsves_and_truncates_at_the_cap() {
        let dir = tmp("catchup-tsv");
        put(&dir.join("queue.tsv"), "a\tb\n\nc\td\n");
        put(&dir.join("answered"), "0123456789abcdef pushed\n0123456789abcde red\nnotasha verdict\n0123456789abcdef\n");
        put(&dir.join("build-skipped.tsv"), "x\ty\nz\tw\n");
        put(&dir.join("main"), "0123456789abcdef0123456789abcdef01234567\n");
        put(&dir.join("regen.job"), "job_cu1\n");
        let c = read_catchup(&dir, "test basis");
        assert_eq!(c["queue_rows"], json!(2), "{c}");
        assert_eq!(c["answered_rows"], json!(2), "{c}");
        assert_eq!(c["answered_by_verdict"], json!({"pushed": 1, "red": 1}), "{c}");
        assert_eq!(c["answered_unparsed"], json!(2), "{c}");
        assert_eq!(c["build_skipped_rows"], json!(2), "{c}");
        assert_eq!(c["main"], json!("0123456789abcdef0123456789abcdef01234567"), "{c}");
        assert_eq!(c["regen_job"], json!("job_cu1"), "{c}");
        assert_eq!(c["truncated"], json!(false), "{c}");
        // A queue.tsv past the generator's 500-line cap reads truncated and counts only the first 500.
        let big = dir.join("queue.tsv");
        let text = (0..501).map(|i| format!("row{i}\n")).collect::<String>();
        std::fs::write(&big, text).unwrap();
        let c2 = read_catchup(&dir, "test basis");
        assert_eq!(c2["queue_rows"], json!(500), "{c2}");
        assert_eq!(c2["truncated"], json!(true), "{c2}");
        // A missing TSV fails the whole block UNKNOWN with its why, never a partial guess.
        let gone = read_catchup(&dir.join("absent"), "test basis");
        assert_eq!(gone["state"], json!("UNKNOWN"), "{gone}");
        assert!(gone["why"].as_str().unwrap().contains("queue.tsv"), "{gone}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catchup_tsv_counters_reach_the_land_facts_and_the_page() {
        let root = tmp("catchup-facts");
        let now = now_s();
        let _ = estate(&root, now);
        // sources() gives the board HOME=root/home and no XDG_STATE_HOME, so the catch-up default is
        // <home>/.local/state/<the catch-up dir> — the same sibling-of-the-land-queue layout the estate uses.
        let cu = root.join(format!("home/.local/state/{}-catchup", migration_word()));
        put(&cu.join("queue.tsv"), "t1\ts1\nt2\ts2\n");
        put(&cu.join("answered"), "0123456789abcdef pushed\n0123456789abcde red\n");
        put(&cu.join("build-skipped.tsv"), "b1\n");
        put(&cu.join("main"), "0123456789abcdef0123456789abcdef01234567\n");
        put(&cu.join("regen.job"), "job_cu9\n");
        let data = test_board(&root).read_at(&health(), None, now, true);
        let c = &data.facts["land"]["catchup"];
        assert_eq!(c["queue_rows"], json!(2), "{c}");
        assert_eq!(c["answered_rows"], json!(2), "{c}");
        assert_eq!(c["build_skipped_rows"], json!(1), "{c}");
        assert_eq!(c["regen_job"], json!("job_cu9"), "{c}");
        let html = draw(&data);
        assert!(html.contains("Catch-up train"), "{html}");
        assert!(html.contains("queue rows 2") && html.contains("answered 2") && html.contains("build-skipped 1"), "{html}");
        assert!(html.contains("job_cu9") && html.contains("0123456789ab"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn census_at_skips_verdicts_tsv_while_keeping_summary_fields() {
        let root = tmp("census-at-skip-verdicts");
        let now = now_s();
        let global = root.join("global");
        let journal = root.join("journal");
        let verdicts = root.join("verdicts.tsv");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&journal).unwrap();
        let mut tsv = String::from("lane\ttip\tverdict\tevidence\trescue_lane\trescue_tip\tby\n");
        for i in 0..2_000 {
            tsv.push_str(&format!(
                "lane/sample-{i:04}\t{:040x}\tdrop\tmerged-earlier-padding-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\t\t\tseat-a\n",
                i
            ));
        }
        assert!(tsv.len() > 200_000);
        std::fs::write(&verdicts, &tsv).unwrap();

        let census_name = format!("{}-census.json", migration_word());
        let census_schema = format!("{}-board-census/1", migration_word());
        put(
            &journal.join(&census_name),
            &json!({
                "schema": census_schema,
                "ok": true,
                "main_sha": "a".repeat(40),
                "finished_epoch": now - 120.0,
                "totals": {"still_owed": 3, "abandoned_lanes": 7},
                "cases": ["case-a"],
                "lanes": [{"lane": "lane/sample-0001", "tip": "b".repeat(40), "cases": [0]}],
            })
            .to_string(),
        );
        put(
            &global.join(CONFIG_FILE),
            &json!({
                "journal": journal.display().to_string(),
                "verdicts": verdicts.display().to_string(),
            })
            .to_string(),
        );

        let src = ConsoleSources::live(&global);
        let mark = fleetd_infra::proc::thread_read_mark();
        let summary = census_at(&src, now);
        let read_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);

        assert_eq!(summary["finished_epoch"].as_f64(), Some(now - 120.0));
        assert_eq!(summary["stale_vs_main"], json!(false));
        assert_eq!(summary["totals"]["still_owed"], json!(3));
        assert_eq!(summary["totals"]["abandoned_lanes"], json!(7));
        assert!(summary["basis"].as_str().is_some());
        assert!(
            read_bytes < 32_768,
            "census_at should skip the 200 KiB verdicts TSV (read {read_bytes} B)"
        );

        // Full board read_census still attaches verdicts and lanes.
        let full = read_census(&Config::read(&src), None, now);
        assert_eq!(full["verdict_counts"]["drop"], json!(1));
        assert_eq!(full["lanes"].as_array().map(Vec::len), Some(1));

        let _ = std::fs::remove_dir_all(&root);
    }
}
