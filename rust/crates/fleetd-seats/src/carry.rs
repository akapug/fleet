
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::tail::read_proof;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long the recovery view's git reads may take, all told (`fleet handoff recover --git-budget-ms`'s default).
pub const GIT_BUDGET_MS: u64 = 5000;
pub const CARRY_SCAN_BYTES: u64 = 41_943_040;
const CARRY_MEMO_CAP: usize = 64;
const CARRY_CACHE_MAX_BYTES: usize = 16 << 20;
const CARRY_CACHE_MAX_ENTRY_BYTES: usize = 4 << 20;
const CARRY_PROOF_BYTES: usize = 64;
/// Progressive reverse-tail chunk sizes (1 MiB, +3 MiB = 4 MiB, +12 MiB = 16 MiB, then remaining up to `scan_bytes`)
/// used by cold `--recover` scans so transcripts with a recent `compact_boundary` stop early instead of reading 40 MiB.
const CARRY_RECOVER_STEPS: [u64; 3] = [1 << 20, 3 << 20, 12 << 20];

pub struct CarryOptions<'a> {
    pub transcript: &'a Path, pub ring: Option<&'a Path>, pub seat: Option<&'a str>,
    pub recover: bool, pub git_exe: Option<&'a Path>, pub git_budget_ms: u64,
}

fn expand_home(p: &str) -> String {
    let home = std::env::var("HOME").ok();
    fleetd_infra::fs::tilde_path(p, home.as_deref().map(Path::new), fleetd_infra::fs::TILDE_SLASH_NO_BARE).to_string_lossy().into_owned()
}

fn sensitive_path(p: &str) -> bool {
    let full = expand_home(p).to_lowercase();
    let base = full.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let aws = format!("{}/.aws", std::env::var("HOME").unwrap_or_default().to_lowercase());
    base.ends_with(".env") || base.ends_with(".pem") || base.ends_with(".key")
        || base.starts_with(".env") || base.starts_with("credentials") || full.contains("secret")
        || (!aws.is_empty() && (full == aws || full.starts_with(&format!("{aws}/"))))
}

fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_owned(),
        Value::Array(items) => items.iter().filter_map(|b| (b.get("type").and_then(Value::as_str) == Some("text"))
            .then(|| b.get("text").and_then(Value::as_str)).flatten()).collect::<Vec<_>>().join(" ").trim().to_owned(),
        _ => String::new(),
    }
}

fn git_dirty(git_exe: &Path, path: &Path, deadline: Instant) -> bool {
    let (Some(parent), Some(base)) = (path.parent(), path.file_name()) else { return false };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() { return false; }
    let mut cmd = Command::new(git_exe);
    cmd.args([
        "--no-optional-locks",
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-C",
    ])
    .arg(parent)
    .args(["status", "--porcelain", "--untracked-files=all", "--"])
    .arg(base)
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_CONFIG_NOSYSTEM", "1");
    let Ok(ran) = fleetd_infra::child::capped(&mut cmd, None, remaining, 64 * 1024) else { return false };
    ran.ok() && !ran.out_text().trim().is_empty()
}

fn uncommitted(rows: &[Value], limit: usize, git_exe: &Path, budget_ms: u64) -> Vec<String> {
    let mut edited = BTreeSet::new();
    for r in rows {
        let e_ok = matches!(r.get("e"), Some(Value::Bool(true)) | Some(Value::Number(_))) && r.get("e").and_then(Value::as_i64) != Some(0);
        if e_ok && r.get("ok").and_then(Value::as_i64) == Some(1) {
            edited.extend(r.get("p").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
                .filter(|p| !sensitive_path(p)).map(str::to_owned));
        }
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(budget_ms.min(86_400_000)))
        .unwrap_or_else(Instant::now);
    let mut out = Vec::new();
    for raw in edited.into_iter().take(limit) {
        let exp = expand_home(&raw);
        let p = Path::new(&exp);
        if !p.is_absolute() || !p.exists() || p.is_dir() { continue; }
        if Instant::now() >= deadline { break; }
        if git_dirty(git_exe, p, deadline) { out.push(exp); }
    }
    out
}

fn ring_rows(path: &Path) -> Result<(Vec<Value>, Option<String>), String> {
    let Some(bytes) = crate::wake::read::read_regular(path)? else { return Ok((Vec::new(), None)) };
    let mut rows = Vec::new();
    for line in bytes.split(|&c| c == b'\n').filter(|l| !l.is_empty()) {
        let Ok(Value::Object(d)) = fleetd_infra::json::decode::<Value>(line) else {
            return Ok((Vec::new(), Some("malformed ring row".to_string())));
        };
        if !d.get("t").is_some_and(Value::is_string) {
            return Ok((Vec::new(), Some("malformed ring row".to_string())));
        }
        rows.push(Value::Object(d));
    }
    Ok((rows, None))
}

pub const TAG: &str = "[fleet after-compaction]";

#[derive(Clone, Debug)]
enum CarryRow {
    Boundary,
    Owner(String),
    Assistant(String),
}

#[derive(Clone, Debug)]
struct CachedCarryRow {
    start: u64,
    row: CarryRow,
}

#[derive(Clone)]
struct CarryMemoEntry {
    seq: u64,
    stamp: FileStamp,
    offset: u64,
    proof: Vec<u8>,
    rows: Vec<CachedCarryRow>,
    covers_full_window: bool,
    bytes: usize,
}

#[derive(Default)]
struct CarryCache {
    seq: u64,
    total_bytes: usize,
    entries: BTreeMap<(PathBuf, u64), CarryMemoEntry>,
}

static CARRY_CACHE: LazyLock<Mutex<CarryCache>> = LazyLock::new(|| Mutex::new(CarryCache::default()));

fn carry_row_heap_bytes(row: &CarryRow) -> usize {
    match row {
        CarryRow::Boundary => 0,
        CarryRow::Owner(s) | CarryRow::Assistant(s) => s.capacity(),
    }
}

fn carry_entry_bytes(key: &(PathBuf, u64), entry: &CarryMemoEntry) -> usize {
    std::mem::size_of::<((PathBuf, u64), CarryMemoEntry)>()
        .saturating_add(key.0.as_os_str().len())
        .saturating_add(entry.proof.capacity())
        .saturating_add(entry.rows.capacity().saturating_mul(std::mem::size_of::<CachedCarryRow>()))
        .saturating_add(
            entry
                .rows
                .iter()
                .map(|r| carry_row_heap_bytes(&r.row))
                .fold(0usize, usize::saturating_add),
        )
}

impl CarryCache {
    fn remove(&mut self, key: &(PathBuf, u64)) {
        if let Some(old) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
    }

    fn insert(&mut self, key: (PathBuf, u64), mut entry: CarryMemoEntry) {
        self.remove(&key);
        if entry.rows.capacity() > entry.rows.len().saturating_mul(2).max(32) {
            entry.rows.shrink_to_fit();
        }
        entry.bytes = carry_entry_bytes(&key, &entry);
        if entry.bytes > CARRY_CACHE_MAX_ENTRY_BYTES || entry.bytes > CARRY_CACHE_MAX_BYTES {
            return;
        }
        while self.entries.len() >= CARRY_MEMO_CAP
            || (self.total_bytes.saturating_add(entry.bytes) > CARRY_CACHE_MAX_BYTES && !self.entries.is_empty())
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&oldest);
        }
        let seq = self.seq.wrapping_add(1);
        self.seq = seq;
        entry.seq = seq;
        self.total_bytes = self.total_bytes.saturating_add(entry.bytes);
        self.entries.insert(key, entry);
    }
}

fn parse_carry_line(line: &[u8]) -> Option<CarryRow> {
    if line.is_empty() {
        return None;
    }
    let interesting = line.windows(16).any(|w| w == b"compact_boundary")
        || line.windows(9).any(|w| w == b"assistant")
        || line.windows(5).any(|w| w == b"human");
    if !interesting {
        return None;
    }
    let r = fleetd_infra::json::decode::<Value>(line).ok()?;
    if r.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    if r.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
        return Some(CarryRow::Boundary);
    }
    let txt = r.get("message").and_then(|m| m.get("content")).map(content_text).unwrap_or_default();
    if txt.is_empty() {
        return None;
    }
    match r.get("type").and_then(Value::as_str) {
        Some("user") if r.get("turnOrigin").and_then(Value::as_str) == Some("human") => Some(CarryRow::Owner(txt)),
        Some("assistant") => Some(CarryRow::Assistant(txt)),
        _ => None,
    }
}

/// Read carry rows from `path` bounded to at most `scan_bytes` of its tail, following appends incrementally by offset
/// and serving unchanged files from memory with zero transcript bytes read. When `recover_only` is true on a cold
/// miss, scans backwards from EOF in growing chunks (`1 -> 4 -> 16 -> scan_bytes` MiB) and stops as soon as a
/// `compact_boundary` is reached; a later non-recover call upgrades the entry to the full tail window.
fn read_carry_rows(path: &Path, scan_bytes: u64, recover_only: bool) -> Result<Vec<CarryRow>, std::io::Error> {
    let scan_bytes = scan_bytes.max(1);
    let key = (path.to_path_buf(), scan_bytes);
    let mut file = match fleetd_infra::transcript::open_own(path) {
        Ok(file) => file,
        Err(e) => {
            evict_carry_entry(&key);
            return Err(e);
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(e) => {
            evict_carry_entry(&key);
            return Err(e);
        }
    };
    if !meta.is_file() {
        evict_carry_entry(&key);
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let stamp = FileStamp::from_meta(&meta);
    let file_len = stamp.len;

    let prior = {
        let mut cache = CARRY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
        let seq = cache.seq.wrapping_add(1);
        cache.seq = seq;
        if let Some(entry) = cache.entries.get_mut(&key) {
            if entry.covers_full_window || recover_only {
                if entry.stamp == stamp {
                    entry.seq = seq;
                    return Ok(entry.rows.iter().map(|r| r.row.clone()).collect());
                }
                Some(entry.clone())
            } else {
                None
            }
        } else {
            None
        }
    };

    // Fast incremental follow: same inode, file grew within scan_bytes, and trailing proof bytes at old offset match.
    if let Some(mut entry) = prior {
        let same_inode = entry.stamp.dev == stamp.dev && entry.stamp.ino == stamp.ino;
        let grew = file_len >= entry.offset && file_len.saturating_sub(entry.offset) <= scan_bytes;
        if same_inode && grew && read_proof(&mut file, entry.offset, entry.proof.len()).as_deref() == Some(entry.proof.as_slice()) {
            let delta_len = file_len.saturating_sub(entry.offset);
            let mut buf = Vec::with_capacity(delta_len as usize);
            file.seek(SeekFrom::Start(entry.offset))?;
            file.by_ref().take(delta_len).read_to_end(&mut buf)?;
            let whole_end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
            let mut cursor = entry.offset;
            for raw_line in buf[..whole_end].split_inclusive(|&b| b == b'\n') {
                let line_start = cursor;
                cursor = cursor.saturating_add(raw_line.len() as u64);
                let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
                if let Some(row) = parse_carry_line(line) {
                    entry.rows.push(CachedCarryRow { start: line_start, row });
                }
            }
            let window_start = file_len.saturating_sub(scan_bytes);
            if window_start > 0 {
                // Match cold tail read: a cut read at `window_start > 0` skips to the first `\n` at/after `window_start`,
                // so only lines starting strictly after `window_start` remain in the tail window.
                let keep_from = entry.rows.partition_point(|r| r.start <= window_start);
                if keep_from > 0 {
                    entry.rows.drain(..keep_from);
                }
            }
            let new_offset = entry.offset.saturating_add(whole_end as u64);
            let proof_len = CARRY_PROOF_BYTES.min(new_offset as usize);
            let new_proof = read_proof(&mut file, new_offset, proof_len).unwrap_or_default();
            let mut out: Vec<CarryRow> = entry.rows.iter().map(|r| r.row.clone()).collect();
            if whole_end < buf.len() && (window_start == 0 || new_offset > window_start) {
                if let Some(row) = parse_carry_line(&buf[whole_end..]) {
                    out.push(row);
                }
            }
            entry.offset = new_offset;
            entry.proof = new_proof;
            entry.stamp = stamp;
            store_carry_entry(key, entry);
            return Ok(out);
        }
    }

    // Reverse-expanding cold tail scan for `--recover`: stops as soon as the newest `compact_boundary` is found.
    let window_start = file_len.saturating_sub(scan_bytes);
    if recover_only && file_len.saturating_sub(window_start) > CARRY_RECOVER_STEPS[0] {
        let mut cursor_end = file_len;
        let mut carry_tail: Vec<u8> = Vec::new();
        let mut chunks: Vec<Vec<CachedCarryRow>> = Vec::new();
        let mut step_idx = 0usize;
        let mut tail_trimmed = false;
        let mut committed_offset = file_len;
        let mut unterminated: Option<CarryRow> = None;
        let mut saw_record = false;
        let mut found_boundary = false;
        let mut reached_window_start = false;

        while cursor_end > window_start {
            let step = CARRY_RECOVER_STEPS.get(step_idx).copied().unwrap_or(cursor_end - window_start);
            step_idx += 1;
            let chunk_start = cursor_end.saturating_sub(step).max(window_start);
            let to_read = (cursor_end - chunk_start) as usize;
            let mut buf = Vec::with_capacity(to_read + carry_tail.len());
            file.seek(SeekFrom::Start(chunk_start))?;
            file.by_ref().take(to_read as u64).read_to_end(&mut buf)?;
            buf.extend_from_slice(&carry_tail);
            carry_tail.clear();

            if !tail_trimmed {
                if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
                    let trailing = &buf[last_nl + 1..];
                    committed_offset = chunk_start.saturating_add((last_nl + 1) as u64);
                    if !trailing.is_empty() {
                        if let Some(row) = parse_carry_line(trailing) {
                            if matches!(row, CarryRow::Boundary) {
                                found_boundary = true;
                            }
                            unterminated = Some(row);
                            saw_record = true;
                        } else if matches!(fleetd_infra::json::decode::<Value>(trailing), Ok(Value::Object(_))) {
                            saw_record = true;
                        }
                    }
                    buf.truncate(last_nl + 1);
                    tail_trimmed = true;
                } else if chunk_start > window_start {
                    carry_tail = buf;
                    cursor_end = chunk_start;
                    continue;
                } else {
                    reached_window_start = true;
                    if window_start == 0 {
                        committed_offset = 0;
                        if let Some(row) = parse_carry_line(&buf) {
                            unterminated = Some(row);
                            saw_record = true;
                        } else if matches!(fleetd_infra::json::decode::<Value>(&buf), Ok(Value::Object(_))) {
                            saw_record = true;
                        }
                    } else {
                        committed_offset = file_len;
                    }
                    break;
                }
            }

            let body_start = if chunk_start > 0 {
                let first_nl = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
                if chunk_start > window_start && first_nl < buf.len() {
                    carry_tail = buf[..=first_nl].to_vec();
                }
                first_nl.saturating_add(1).min(buf.len())
            } else {
                0
            };

            let mut chunk_rows = Vec::new();
            let mut line_cursor = chunk_start.saturating_add(body_start as u64);
            for raw_line in buf[body_start..].split_inclusive(|&b| b == b'\n') {
                let line_start = line_cursor;
                line_cursor = line_cursor.saturating_add(raw_line.len() as u64);
                let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
                if let Some(row) = parse_carry_line(line) {
                    if matches!(row, CarryRow::Boundary) {
                        found_boundary = true;
                    }
                    chunk_rows.push(CachedCarryRow { start: line_start, row });
                    saw_record = true;
                } else if !saw_record && matches!(fleetd_infra::json::decode::<Value>(line), Ok(Value::Object(_))) {
                    saw_record = true;
                }
            }
            chunks.push(chunk_rows);
            cursor_end = chunk_start;
            if chunk_start == window_start {
                reached_window_start = true;
            }
            if found_boundary {
                break;
            }
        }

        let mut rows: Vec<CachedCarryRow> = chunks.into_iter().rev().flatten().collect();
        if found_boundary && !reached_window_start {
            if matches!(unterminated, Some(CarryRow::Boundary)) {
                rows.clear();
            } else if let Some(cut) = rows.iter().rposition(|r| matches!(r.row, CarryRow::Boundary)) {
                rows.drain(..cut);
            }
        }
        let proof_len = CARRY_PROOF_BYTES.min(committed_offset as usize);
        let proof = read_proof(&mut file, committed_offset, proof_len).unwrap_or_default();
        let mut out: Vec<CarryRow> = rows.iter().map(|r| r.row.clone()).collect();
        if let Some(row) = unterminated {
            out.push(row);
        }
        if reached_window_start && out.is_empty() && file_len > 0 && !saw_record {
            evict_carry_entry(&key);
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "it holds no transcript record"));
        }
        store_carry_entry(
            key,
            CarryMemoEntry {
                seq: 0,
                stamp,
                offset: committed_offset,
                proof,
                rows,
                covers_full_window: reached_window_start,
                bytes: 0,
            },
        );
        return Ok(out);
    }

    let start = window_start;
    file.seek(SeekFrom::Start(start))?;
    let to_read = file_len.saturating_sub(start);
    let mut raw = Vec::with_capacity(to_read as usize);
    file.by_ref().take(to_read).read_to_end(&mut raw)?;
    let body_start = if start > 0 {
        match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => nl + 1,
            None => raw.len(),
        }
    } else {
        0
    };
    let slice = &raw[body_start..];
    let whole_end = slice.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let mut rows = Vec::new();
    let mut cursor = start.saturating_add(body_start as u64);
    for raw_line in slice[..whole_end].split_inclusive(|&b| b == b'\n') {
        let line_start = cursor;
        cursor = cursor.saturating_add(raw_line.len() as u64);
        let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
        if let Some(row) = parse_carry_line(line) {
            rows.push(CachedCarryRow { start: line_start, row });
        }
    }
    let committed_offset = start.saturating_add(body_start as u64).saturating_add(whole_end as u64);
    let proof_len = CARRY_PROOF_BYTES.min(committed_offset as usize);
    let proof = read_proof(&mut file, committed_offset, proof_len).unwrap_or_default();
    let mut out: Vec<CarryRow> = rows.iter().map(|r| r.row.clone()).collect();
    if whole_end < slice.len() {
        if let Some(row) = parse_carry_line(&slice[whole_end..]) {
            out.push(row);
        }
    }
    let record = |line: &[u8]| matches!(fleetd_infra::json::decode::<Value>(line), Ok(Value::Object(_)));
    if out.is_empty() && !raw.is_empty() && !slice.split(|&b| b == b'\n').any(record) {
        evict_carry_entry(&key);
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "it holds no transcript record"));
    }
    store_carry_entry(
        key,
        CarryMemoEntry {
            seq: 0,
            stamp,
            offset: committed_offset,
            proof,
            rows,
            covers_full_window: true,
            bytes: 0,
        },
    );
    Ok(out)
}

fn evict_carry_entry(key: &(PathBuf, u64)) {
    let mut cache = CARRY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.remove(key);
}

fn store_carry_entry(key: (PathBuf, u64), entry: CarryMemoEntry) {
    let mut cache = CARRY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.insert(key, entry);
}

pub fn render_block(opts: &CarryOptions<'_>) -> Result<String, String> {
    render_block_bounded(opts, CARRY_SCAN_BYTES)
}

/// [`render_block`] bounded to at most `scan_bytes` of the transcript's tail (incremental follow on appends).
pub fn render_block_bounded(opts: &CarryOptions<'_>, scan_bytes: u64) -> Result<String, String> {
    let rows = read_carry_rows(opts.transcript, scan_bytes, opts.recover)
        .map_err(|e| format!("transcript unreadable: {}: {e}", opts.transcript.display()))?;
    let cut = rows.iter().rposition(|r| matches!(r, CarryRow::Boundary)).unwrap_or(rows.len());
    let window = if opts.recover { if cut < rows.len() { &rows[cut + 1..] } else { &rows[..] } } else { &rows[..cut] };
    let (mut owners, mut said) = (Vec::new(), Vec::new());
    for r in window {
        match r {
            CarryRow::Owner(txt) => owners.push(txt.clone()),
            CarryRow::Assistant(txt) => said.push(txt.clone()),
            CarryRow::Boundary => {}
        }
    }
    let (ring_rows, ring_why) = match opts.ring { Some(p) => ring_rows(p)?, None => (Vec::new(), None) };
    let mut bgs = BTreeMap::new();
    if ring_why.is_none() {
        for r in &ring_rows {
            if let Some(id) = r.get("bg").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                bgs.insert(id.to_owned(), r.get("bk").and_then(Value::as_str).unwrap_or("task").to_owned());
            }
        }
    }
    let lost = if opts.recover { uncommitted(&ring_rows, 40, opts.git_exe.unwrap_or(Path::new("git")), opts.git_budget_ms) } else { Vec::new() };
    let mut lines = vec![format!("{TAG} What carries over, read from the transcript and fleet's recorder, not from the summary; each line names its source.")];
    lines.push(format!("Carry block ({}):", opts.seat.unwrap_or("seat")));
    if !lost.is_empty() { lines.push(format!("UNCOMMITTED EDITS AT RISK (git status in their worktree still shows them; save or recover these first): {}", lost.join("; "))); }
    if !owners.is_empty() { lines.push("Owner's words:".into()); lines.extend(owners.into_iter().map(|s| format!("  {s}"))); }
    if !said.is_empty() { lines.push("You said in this window:".into()); lines.extend(said.into_iter().map(|s| format!("  {s}"))); }
    lines.push(format!("Working set (the recorder's last tool calls {}, newest first):", if opts.recover { "through the transcript tail" } else { "before this compaction" }));
    if let Some(why) = ring_why {
        lines.push(format!("  working set UNKNOWN: {why}; no recorded identity trusted"));
    }
    if !bgs.is_empty() {
        if opts.recover { lines.push(format!("  background tasks: Recorded tasks: {} (liveness not checked)", bgs.len())); }
        else { lines.extend(bgs.into_iter().map(|(id, kind)| format!("  background tasks: {id} ({kind})"))); }
    }
    lines.push(format!("fleet now carry --transcript {} --whole{}", opts.transcript.display(), if opts.recover { " --recover" } else { "" }));
    Ok(lines.join("\n"))
}

pub const FACTS_SCOPE_ENV: &str = "FLEET_FACTS_SCOPE";
pub const FACTS_SCOPE_KEY: &str = "carry.facts_scope";
pub const FACTS_MAX_CHARS: usize = 3500;
pub const FACTS_POINTER: &str = "fleet capacity board --project <name>";
const FACT_FIELDS: [&str; 7] = ["family", "model", "pool_group", "lanes", "project", "role", "state"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactsScope { Team, All }
impl FactsScope {
    pub fn parse(raw: Option<&str>) -> Self { if raw == Some("all") { Self::All } else { Self::Team } }
    pub fn as_str(self) -> &'static str { match self { Self::Team => "team", Self::All => "all" } }
}

/// Start environment for the carry plugin on a Claude seat, including `FLEET_FACTS_SCOPE` (default `"team"`).
/// It carries no git identity: a seat commits as the identity its own `git -c user.name=...` names, and a
/// GIT_AUTHOR_* or GIT_COMMITTER_* entry here would override that for every commit the seat makes.
pub fn carry_env(global_dir: &Path, settings: &Map<String, Value>) -> BTreeMap<String, String> {
    let st = global_dir.join(".state");
    let mut env = BTreeMap::from([
        ("FLEET_CARRY_DIR".into(), st.join("powercompact").to_string_lossy().into_owned()),
        ("FLEET_FACTS_FILE".into(), st.join("rulehost/seat-facts.json").to_string_lossy().into_owned()),
        ("CLAUDE_CODE_ENABLE_FUNCTION_HOOKS".into(), "1".into()),
    ]);
    env.insert("FLEET_CARRY_TAIL_PCT".into(), "10".into());
    if let Some(n) = settings.get("compaction.carry_max_pct").and_then(Value::as_i64) {
        env.insert("FLEET_CARRY_MAX_PCT".into(), n.to_string());
    }
    // Read by plugins/fleet-carry/hooks/register.ts at each compaction.
    let names = settings.get("skills.restore_drop_stale").and_then(Value::as_bool).unwrap_or(true);
    env.insert("FLEET_CARRY_SKILL_NAMES".into(), if names { "1" } else { "0" }.into());
    match settings.get(FACTS_SCOPE_KEY) {
        None => { env.insert(FACTS_SCOPE_ENV.into(), "team".into()); }
        Some(Value::String(s)) if matches!(s.as_str(), "team" | "all") => { env.insert(FACTS_SCOPE_ENV.into(), s.clone()); }
        Some(_) => {}
    }
    env
}

fn cell(v: Option<&Value>) -> String {
    let raw = match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => n.to_string(),
        _ => return "UNKNOWN".into(),
    };
    let clean: String = raw.chars().map(|c| if matches!(c, '|' | '\r' | '\n') { ' ' } else { c }).collect();
    if !clean.is_empty() && clean.chars().count() <= 128 { clean } else { "UNKNOWN".into() }
}

fn groups_of(facts: Option<&Value>, seats: &Map<String, Value>, key: &str) -> Vec<Vec<String>> {
    facts.and_then(|f| f.get("groups")).and_then(|g| g.get(key)).and_then(Value::as_array).into_iter().flatten()
        .filter_map(|g| {
            let a = g.as_array().filter(|a| a.len() >= 2)?;
            a.iter().map(|v| v.as_str().filter(|s| seats.contains_key(*s)).map(str::to_owned)).collect()
        }).collect()
}

fn cells_of(seats: &Map<String, Value>, name: &str) -> [String; 7] {
    let get = |k: &str| seats.get(name).and_then(Value::as_object).and_then(|m| m.get(k));
    let (used, cap) = (get("lanes_used").filter(|v| !v.is_null()), get("lanes_cap").filter(|v| !v.is_null()));
    let lanes = if used.is_none() && cap.is_none() { "UNKNOWN".into() } else { format!("{}/{}", cell(used), cell(cap)) };
    let pool = get("pool_group").and_then(Value::as_str).filter(|s| fleetd_infra::crypto::is_lower_hex(s, 16));
    [cell(get("family")), cell(get("model")), pool.unwrap_or("UNKNOWN").into(), lanes, cell(get("project")), cell(get("role")), cell(get("state"))]
}

/// The one line a seat reads about its own account: `you run on LABEL, verified HH:MM by HOW, N percent of its week left`,
/// UNKNOWN with why where it is not proven. None when the facts carry no account for it (a publisher from before this).
fn account_line(account: &Map<String, Value>) -> String {
    let Some(label) = account.get("label").and_then(Value::as_str) else {
        return format!("you run on UNKNOWN: {}", account.get("unknown").and_then(Value::as_str).unwrap_or("its login did not read"));
    };
    let at = account.get("verified_at").and_then(Value::as_f64).map_or("UNKNOWN".into(), |at| crate::wake::rest::epoch_ts(at).get(11..16).map_or("UNKNOWN".to_owned(), |hm| format!("{hm}Z")));
    let left = account.get("week_left_pct").and_then(Value::as_f64).map_or("UNKNOWN percent".into(), |pct| format!("{} percent", pct.floor() as i64));
    format!("you run on {label}, verified {at} by {}, {left} of its week left", account.get("how").and_then(Value::as_str).unwrap_or("UNKNOWN"))
}

/// Render the fleet facts card (team scope by default; `all` restores the whole roster table).
pub fn facts_card(facts: Option<&Value>, self_seat: Option<&str>, source: &str, why: Option<&str>, scope: FactsScope) -> String {
    let empty = Map::new();
    let seats = facts.and_then(|f| f.get("seats")).and_then(Value::as_object).unwrap_or(&empty);
    let mut others: Vec<String> = seats.keys().filter(|n| Some(n.as_str()) != self_seat).cloned().collect();
    others.sort();
    let (pg, mg) = (groups_of(facts, seats, "same_pool"), groups_of(facts, seats, "same_model"));
    let why_tail = why.filter(|w| !w.is_empty()).map(|w| format!("; {w}")).unwrap_or_default();
    let intro = format!(
        "FLEET FACTS (computed by fleet, not assumed; as of {}, version {}{why_tail}; source {}). UNKNOWN means fleet does not know: ask or check, never guess.",
        cell(facts.and_then(|f| f.get("as_of"))), cell(facts.and_then(|f| f.get("version"))), cell(Some(&Value::String(source.into()))),
    );
    let (names, sp, sm, after) = if scope == FactsScope::All {
        (self_seat.map(str::to_owned).into_iter().chain(others).collect::<Vec<_>>(), pg, mg, Vec::new())
    } else {
        let proj = self_seat.and_then(|s| seats.get(s)).and_then(|v| v.get("project")).and_then(Value::as_str).filter(|p| !p.is_empty());
        let ours = |n: &str| proj.is_some() && seats.get(n).and_then(|v| v.get("project")).and_then(Value::as_str) == proj;
        let sharers: BTreeSet<&str> = pg.iter().chain(&mg).filter(|g| self_seat.is_some_and(|s| g.iter().any(|m| m == s))).flat_map(|g| g.iter().map(String::as_str)).collect();
        let names: Vec<String> = self_seat.map(str::to_owned).into_iter()
            .chain(others.iter().filter(|n| ours(n)).cloned())
            .chain(others.iter().filter(|n| !ours(n) && sharers.contains(n.as_str())).cloned()).collect();
        let team: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        let held = |g: &&Vec<String>| g.iter().any(|n| Some(n.as_str()) == self_seat || ours(n));
        let (sp, sm): (Vec<_>, Vec<_>) = (pg.iter().filter(held).cloned().collect(), mg.iter().filter(held).cloned().collect());
        let mut by_p: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for name in others.iter().filter(|n| !team.contains(n.as_str())) {
            let p = seats.get(name).and_then(|v| v.get("project"));
            let pc = cell(p);
            let k = if p.is_some_and(Value::is_string) && pc != "UNKNOWN" { pc } else { "(no project)".into() };
            let e = by_p.entry(k).or_insert((0, 0));
            e.0 += 1;
            if seats.get(name).and_then(|v| v.get("state")).and_then(Value::as_str) == Some("Working") { e.1 += 1; }
        }
        let mut keys: Vec<String> = by_p.keys().cloned().collect();
        keys.sort_by(|a, b| (a == "(no project)").cmp(&(b == "(no project)")).then_with(|| a.cmp(b)));
        let projs: Vec<String> = keys.iter().map(|p| { let (n, w) = by_p[p]; if w > 0 { format!("{p} {n} ({w} burning)") } else { format!("{p} {n}") } }).collect();
        let (op, om) = (pg.len() - sp.len(), mg.len() - sm.len());
        let rest = if op > 0 || om > 0 { format!("; {op} other same-pool and {om} other same-model group(s) in seat.facts") } else { String::new() };
        let mut after = Vec::new();
        if !projs.is_empty() {
            let mut k = projs.len();
            let make = |k: usize| format!("other projects: {}{} -> {FACTS_POINTER}{rest}", projs[..k].join(", "), if k < projs.len() { format!(", +{} more", projs.len() - k) } else { String::new() });
            while k > 0 && make(k).len() > FACTS_MAX_CHARS / 4 { k -= 1; }
            after.push(make(k));
        } else if !rest.is_empty() { after.push(format!("other groups{}", &rest[1..])); }
        (names, sp, sm, after)
    };
    let rows: Vec<(String, [String; 7])> = names.iter().map(|n| (n.clone(), cells_of(seats, n))).collect();
    let keep: [bool; 7] = std::array::from_fn(|i| scope == FactsScope::All || rows.iter().any(|(_, c)| c[i] != "UNKNOWN"));
    let fields: Vec<&str> = FACT_FIELDS.iter().enumerate().filter(|&(i, _)| keep[i]).map(|(_, f)| *f).collect();
    let dropped: Vec<&str> = FACT_FIELDS.iter().enumerate().filter(|&(i, _)| !keep[i]).map(|(_, f)| *f).collect();
    let mine = self_seat.and_then(|s| seats.get(s)).and_then(|v| v.get("account")).and_then(Value::as_object).map(account_line);
    let head: Vec<String> = std::iter::once(intro).chain(mine).chain([format!("| seat |{}", fields.iter().map(|f| format!(" {f} |")).collect::<String>()), format!("|{}", " --- |".repeat(fields.len() + 1))]).collect();
    let mut tail: Vec<String> = [("same pool", &sp), ("same model", &sm)].into_iter().map(|(label, sets)| {
        let j: Vec<String> = sets.iter().map(|g| g.iter().map(|s| cell(Some(&Value::String(s.clone())))).collect::<Vec<_>>().join(" + ")).collect();
        let line = format!("{label}: {}", if j.is_empty() { "UNKNOWN".into() } else { j.join("; ") });
        if line.len() <= FACTS_MAX_CHARS / 4 { line } else { format!("{label}: (past card bound; see seat.facts)") }
    }).collect();
    tail.extend(after);
    if !dropped.is_empty() { tail.push(format!("UNKNOWN: {} not published for these seats", dropped.join(", "))); }
    let (mut lines, omitted) = (head.clone(), format!("({} more seat(s) past this card's bound; see seat.facts)", names.len()));
    let mut used: usize = head.iter().chain(std::iter::once(&omitted)).chain(&tail).map(String::len).sum::<usize>() + head.len() + tail.len();
    let mut shown = 0usize;
    for (name, cells) in &rows {
        let cols: String = cells.iter().enumerate().filter(|&(i, _)| keep[i]).map(|(_, c)| format!(" {c} |")).collect();
        let row = format!("| {} |{cols}", cell(Some(&Value::String(name.clone()))));
        if used + row.len() + 1 > FACTS_MAX_CHARS { break; }
        used += row.len() + 1;
        lines.push(row);
        shown += 1;
    }
    if shown < names.len() { lines.push(format!("({} more seat(s) past this card's bound; see seat.facts)", names.len() - shown)); }
    lines.extend(tail);
    lines.join("\n")
}

const SCORES_FILE: &str = "scores.jsonl";
/// One terminal record per fold identity under the store, `<session>.<fold id>.json` (the kept client's `carryFoldsPath`).
const FOLDS_DIR: &str = "folds";
pub const FOLD_SCAN_BYTES: u64 = 16 << 20;

fn plain_name(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s != "." && s != ".." && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// How long before its SessionStart(compact) was asked a compaction's own boundary may be stamped. A fold follows
/// the one before it by minutes.
pub const FOLD_OWN_SLACK_S: f64 = 2.0;

/// The `after_fold` of a transcript's first fold: the transcript was read whole and holds no main-thread boundary before
/// it. Not a uuid shape (`plain_name` admits it; Claude Code's boundary uuids are 36 characters with dashes), so it never
/// names a boundary. A tail read that was cut and found none is unknown, not first: that fold is scored unkeyed.
pub const FIRST_FOLD: &str = "start";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoldMarks {
    /// The fold's identity: its own main-thread `compact_boundary` uuid, the first one stamped at or after
    /// `asked_at - FOLD_OWN_SLACK_S`. None until Claude Code has written it.
    pub fold: Option<String>,
    /// The main-thread boundary the fold follows: the last one before its own, or [`FIRST_FOLD`] for a transcript read
    /// whole with none. It is what a writer can read while the fold is being answered (the kept client's `foldID`,
    /// go/client/cmd/fleet/carry.go), so it keys the fold's one terminal record ([`record_fold_score`]). None when
    /// unknown (a cut tail with no boundary, an unreadable transcript).
    pub after: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct FoldScan {
    /// (device, inode) of the file read; another file starts over.
    id: Option<(u64, u64)>,
    /// The byte after the last whole line read.
    offset: u64,
    /// The starting byte of the window that seeded `seen` (so we know how far back `seen` covers).
    window_start: u64,
    /// The byte offset of the first complete line parsed into `seen` (always at a line boundary when `< offset`).
    first_complete: u64,
    /// Trailing proof bytes ending at `offset` (verifies append-only continuity across cached calls).
    proof: Vec<u8>,
    /// Whether the first read began past the file's start (its tail was cut).
    cut: bool,
    /// (uuid, stamp, byte offset) of each boundary read, oldest first.
    seen: Vec<(String, Option<f64>, u64)>,
    /// Last SessionStart carry in file order. No transcript content survives in the cache.
    receipt: Option<(u64, String)>,
    readable: bool,
    /// The next read starts inside a record (the cut tail's first line): skip to its end.
    partial: bool,
    /// The unparsed prefix `[window_start, first_complete)`: a cut record whose head lies before `window_start`.
    /// Kept so a backward prepend completes that record from the earlier bytes instead of re-reading the tail.
    head: Vec<u8>,
}

/// `[start..end)` of the transcript `path` names as one buffer: the shared warm tail window where it
/// reaches, the file itself for the uncovered prefix — or None when the warm window cannot vouch for
/// the span (a different file, a shrunk one, nothing warm), and the caller reads it exactly as before.
fn file_span(file: &mut fs::File, path: &Path, id: (u64, u64), start: u64, end: u64) -> Option<Vec<u8>> {
    let span = fleetd_infra::transcript::warm_span(path, id, start, end)?;
    let mut buf = Vec::with_capacity((end - start) as usize);
    file.seek(SeekFrom::Start(start)).ok()?;
    fleetd_infra::transcript::span_read(file, end - start, Some(&span)).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 == end - start).then_some(buf)
}

const FOLD_SCAN_CACHE_CAP: usize = 64;
const FOLD_SCAN_WINDOWS: &[u64] = &[512 * 1024, 2 * 1024 * 1024, FOLD_SCAN_BYTES];

/// The progressive cold windows under `bound`: `512 KiB -> 2 MiB -> 16 MiB` clipped to the bound, ending at it.
fn fold_scan_windows(bound: u64) -> Vec<u64> {
    let bound = bound.clamp(1, FOLD_SCAN_BYTES);
    let mut windows: Vec<u64> = Vec::new();
    for window in FOLD_SCAN_WINDOWS.iter().copied().chain(std::iter::once(bound)) {
        let window = window.min(bound);
        if windows.last() != Some(&window) {
            windows.push(window);
        }
    }
    windows
}

#[derive(Default)]
struct FoldScanCache {
    seq: u64,
    entries: HashMap<PathBuf, (u64, FoldScan)>,
}

static FOLD_SCAN_CACHE: LazyLock<Mutex<FoldScanCache>> = LazyLock::new(|| Mutex::new(FoldScanCache::default()));

/// Clone the cached incremental [`FoldScan`] for `transcript`, or a fresh default on miss.
pub fn cached_fold_scan(transcript: &Path) -> FoldScan {
    let mut cache = FOLD_SCAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let seq = cache.seq.wrapping_add(1);
    cache.seq = seq;
    if let Some((used, scan)) = cache.entries.get_mut(transcript) {
        *used = seq;
        return scan.clone();
    }
    FoldScan::default()
}

/// Save an updated [`FoldScan`] into the bounded process-wide cache for `transcript`.
pub fn save_fold_scan(transcript: &Path, scan: FoldScan) {
    if !scan.readable {
        return;
    }
    let mut cache = FOLD_SCAN_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let seq = cache.seq.wrapping_add(1);
    cache.seq = seq;
    if !cache.entries.contains_key(transcript) && cache.entries.len() >= FOLD_SCAN_CACHE_CAP {
        if let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, (u, _))| *u)
            .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&oldest);
        }
    }
    cache.entries.insert(transcript.to_path_buf(), (seq, scan));
}

/// Only the fingerprint of the delivered witness line, not a copy of the carry.
pub fn fold_receipt(text: &str) -> Option<String> {
    text.lines().rev().find(|s| s.starts_with("WITNESS: session=")).map(|s| fleetd_infra::crypto::sha256_hex(s.as_bytes()))
}

impl FoldScan {
    /// A receipt affects only when we stop waiting. The scorer still checks each retained record.
    pub fn replay_arrived(&self, fold: &str, wanted: &str) -> bool {
        let Some((offset, receipt)) = &self.receipt else { return false };
        receipt == wanted && self.seen.iter().rev().find(|(_, _, at)| at < offset).is_some_and(|(id, _, _)| id == fold)
    }

    fn parse_boundaries(slice: &[u8], mut offset: u64, out: &mut Vec<(String, Option<f64>, u64)>, receipt: &mut Option<(u64, String)>) {
        for line in slice.split_inclusive(|&b| b == b'\n') {
            let start = offset;
            offset += line.len() as u64;
            let Ok(text) = std::str::from_utf8(line) else { continue };
            // The same witness is also echoed inside large request blobs. Don't decode those.
            if !text.contains("\"compact_boundary\"") && !(text.contains("\"hook_additional_context\"") && text.contains("WITNESS: session=")) {
                continue;
            }
            let Ok(r) = fleetd_infra::json::decode::<Value>(line) else { continue };
            if r.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) { continue; }
            if r["type"] == "attachment" && receipt.as_ref().is_none_or(|(at, _)| start > *at) {
                let a = &r["attachment"];
                if a["type"] == "hook_additional_context" && a["hookEvent"] == "SessionStart" {
                    let body = &a["content"];
                    let mark = body.as_str().and_then(fold_receipt).or_else(|| body.as_array()?.iter().rev().filter_map(Value::as_str).find_map(fold_receipt));
                    if let Some(mark) = mark { *receipt = Some((start, mark)); }
                }
            }
            if r["type"] != "system" || r["subtype"] != "compact_boundary" { continue; }
            let Some(uuid) = r.get("uuid").and_then(Value::as_str).filter(|u| plain_name(u)) else { continue };
            let at = r.get("timestamp").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339);
            out.push((uuid.to_owned(), at.map(fleetd_infra::time::UtcTimestamp::as_unix_f64), start));
        }
    }

    fn scan_window(&mut self, path: &Path, file: &mut fs::File, id: (u64, u64), file_len: u64, window: u64) -> bool {
        let offset = file_len.saturating_sub(window);
        *self = FoldScan {
            id: Some(id),
            offset,
            window_start: offset,
            first_complete: file_len,
            proof: Vec::new(),
            cut: offset > 0,
            seen: Vec::new(),
            receipt: None,
            readable: false,
            partial: offset > 0,
            head: Vec::new(),
        };
        if let Some(buf) = file_span(file, path, id, offset, file_len) {
            return self.ingest_tail(file, &buf);
        }
        self.read_tail_from(file, file_len)
    }

    /// Widen an already-scanned tail backward to `next_start` by reading ONLY the disjoint bytes `[next_start, window_start)` — never a byte already read.
    fn prepend_from(&mut self, path: &Path, file: &mut fs::File, id: (u64, u64), next_start: u64) -> bool {
        if next_start >= self.window_start {
            return true;
        }
        if self.id != Some(id) {
            return self.readable;
        }
        let take = self.window_start - next_start;
        let Ok(cap) = usize::try_from(take) else {
            return self.readable;
        };
        let mut combined = Vec::with_capacity(cap + self.head.len());
        let band = file_span(file, path, id, next_start, self.window_start);
        let filled = match band {
            Some(b) if b.len() == cap => {
                combined.extend_from_slice(&b);
                true
            }
            _ => file.seek(SeekFrom::Start(next_start)).is_ok()
                && file.by_ref().take(take).read_to_end(&mut combined).is_ok(),
        };
        if !filled {
            return self.readable;
        }
        let got = combined.len();
        combined.extend_from_slice(&self.head);
        let skip = if next_start > 0 {
            match combined[..got].iter().position(|&b| b == b'\n') {
                Some(i) => i + 1,
                None => {
                    self.window_start = next_start;
                    self.cut = true;
                    self.head = combined;
                    self.readable = true;
                    return true;
                }
            }
        } else {
            0
        };
        let end = combined.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        if end > skip {
            let mut earlier = Vec::new();
            Self::parse_boundaries(&combined[skip..end], next_start + skip as u64, &mut earlier, &mut self.receipt);
            earlier.extend(std::mem::take(&mut self.seen));
            self.seen = earlier;
        }
        self.head = combined[..skip].to_vec();
        self.window_start = next_start;
        self.first_complete = next_start + skip as u64;
        self.cut = next_start > 0;
        self.readable = true;
        true
    }

    fn read_tail_from(&mut self, file: &mut fs::File, file_len: u64) -> bool {
        let take = file_len.saturating_sub(self.offset).min(FOLD_SCAN_BYTES);
        if take == 0 {
            self.readable = true;
            return true;
        }
        let mut buf = Vec::with_capacity(take as usize);
        if file.seek(SeekFrom::Start(self.offset)).is_err() || file.by_ref().take(take).read_to_end(&mut buf).is_err() {
            return self.readable;
        }
        self.ingest_tail(file, &buf)
    }

    /// The parse half of [`Self::read_tail_from`] over `buf` = the bytes `[self.offset..]` just read
    /// (from the file itself or the shared warm tail window — the bytes are the same either way).
    fn ingest_tail(&mut self, file: &mut fs::File, buf: &[u8]) -> bool {
        self.readable = true;
        // The cut tail starts inside a record: it is no line of its own.
        let start = if self.partial {
            match buf.iter().position(|&b| b == b'\n') {
                Some(i) => i + 1,
                None => {
                    if self.offset == self.window_start {
                        self.head = buf.to_vec();
                    }
                    return true;
                }
            }
        } else {
            0
        };
        let Some(end) = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1).filter(|&e| e >= start) else { return true };
        if self.offset == self.window_start {
            self.first_complete = self.window_start + start as u64;
            self.head = buf[..start].to_vec();
        }
        Self::parse_boundaries(&buf[start..end], self.offset + start as u64, &mut self.seen, &mut self.receipt);
        self.offset += end as u64;
        self.partial = false;
        let plen = CARRY_PROOF_BYTES.min(self.offset as usize);
        self.proof = if end >= plen {
            buf[end - plen..end].to_vec()
        } else {
            read_proof(file, self.offset, plen).unwrap_or_default()
        };
        true
    }

    /// Read what the transcript holds past the last read. False when it does not read.
    pub fn read(&mut self, transcript: &Path) -> bool {
        // fail-open-allow: an unreadable transcript answers what was read so far (nothing: unknown, so the fold is scored unkeyed), never a boundary
        let Ok(mut file) = fleetd_infra::fs::open_no_follow(transcript, fs::OpenOptions::new().read(true), false) else {
            return self.readable;
        };
        let Ok(meta) = file.metadata() else { return self.readable };
        if !meta.is_file() {
            return self.readable;
        }
        let id = (meta.dev(), meta.ino());
        let file_len = meta.len();
        let can_resume = self.id == Some(id)
            && file_len >= self.offset
            && (self.offset == 0
                || read_proof(&mut file, self.offset, self.proof.len()).as_deref() == Some(self.proof.as_slice()));
        if !can_resume {
            return self.scan_window(transcript, &mut file, id, file_len, FOLD_SCAN_BYTES);
        }
        self.read_tail_from(&mut file, file_len)
    }

    /// Like [`Self::read`], using progressive tail windows (`512 KiB -> 2 MiB -> 16 MiB`) on a cold start
    /// and stopping as soon as the prior boundary before `asked_at` is found (or the whole file is read).
    /// Produces identical [`FoldMarks`] to [`Self::read`] while avoiding 16 MiB cold reads when a recent boundary exists.
    pub fn read_for(&mut self, transcript: &Path, asked_at: f64) -> bool {
        self.read_for_bounded(transcript, asked_at, FOLD_SCAN_BYTES)
    }

    /// [`Self::read_for`] under an explicit `bound` (`carry.fold_scan_bytes`, tighten-only): a cold read takes
    /// at most `bound` trailing bytes of the transcript, in the same disjoint progressive windows clipped to it.
    pub fn read_for_bounded(&mut self, transcript: &Path, asked_at: f64, bound: u64) -> bool {
        let bound = bound.clamp(1, FOLD_SCAN_BYTES);
        // fail-open-allow: an unreadable transcript answers what was read so far (nothing: unknown, so the fold is scored unkeyed), never a boundary
        let Ok(mut file) = fleetd_infra::fs::open_no_follow(transcript, fs::OpenOptions::new().read(true), false) else {
            return self.readable;
        };
        let Ok(meta) = file.metadata() else { return self.readable };
        if !meta.is_file() {
            return self.readable;
        }
        let id = (meta.dev(), meta.ino());
        let file_len = meta.len();
        let can_resume = self.id == Some(id)
            && file_len >= self.offset
            && file_len.saturating_sub(self.offset) <= bound
            && (self.offset == 0
                || read_proof(&mut file, self.offset, self.proof.len()).as_deref() == Some(self.proof.as_slice()));
        let mut seeded = false;
        if can_resume {
            let ok = self.read_tail_from(&mut file, file_len);
            if !self.cut || self.marks(asked_at).after.is_some() {
                return ok;
            }
            let covered = file_len.saturating_sub(self.window_start);
            if covered >= bound {
                return ok;
            }
            seeded = ok;
        }
        for window in fold_scan_windows(bound) {
            let ok = if seeded {
                self.prepend_from(transcript, &mut file, id, file_len.saturating_sub(window))
            } else {
                self.scan_window(transcript, &mut file, id, file_len, window)
            };
            if !ok {
                return self.readable;
            }
            seeded = true;
            if !self.cut || self.marks(asked_at).after.is_some() {
                return true;
            }
        }
        self.readable
    }

    /// The byte offset of `fold`'s own boundary line when this scan read it — the position a reader of
    /// the records after it (the fold score's held-turn count) can start from instead of re-guessing a tail.
    pub fn boundary_offset(&self, fold: &str) -> Option<u64> {
        self.seen.iter().rev().find(|(id, _, _)| id == fold).map(|(_, _, at)| *at)
    }

    /// The marks of the fold whose SessionStart(compact) was asked at `asked_at` (unix seconds), as read so far. A
    /// boundary with no readable stamp is taken for an older one.
    pub fn marks(&self, asked_at: f64) -> FoldMarks {
        if !self.readable {
            return FoldMarks::default();
        }
        let own = self.seen.iter().position(|(_, at, _)| at.is_some_and(|at| at >= asked_at - FOLD_OWN_SLACK_S));
        let before = own.unwrap_or(self.seen.len());
        let after = match before.checked_sub(1) {
            Some(i) => Some(self.seen[i].0.clone()),
            None if !self.cut => Some(FIRST_FOLD.to_string()),
            None => None,
        };
        FoldMarks { fold: own.map(|i| self.seen[i].0.clone()), after }
    }
}

/// What [`record_fold_score`] did with one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldScore {
    /// The fold's first terminal row: its record is claimed and the row appended.
    Recorded,
    /// Another writer (the kept client's no-answer row, or an earlier run of this one) already scored this fold: no row.
    AlreadyScored,
    Unkeyed,
}

pub fn record_fold_score(store: &Path, row: &Value) -> std::io::Result<FoldScore> {
    let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("");
    let line = fleetd_infra::json::encode_compact_sorted(row).map_err(std::io::Error::other)? + "\n";
    fs::create_dir_all(store)?;
    let (session, fold) = (text("session_id"), text("after_fold"));
    let outcome = if plain_name(session) && plain_name(fold) {
        let dir = store.join(FOLDS_DIR);
        fs::create_dir_all(&dir)?;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let tmp = dir.join(format!(".claim-{}-{nanos}", std::process::id()));
        let written = fleetd_infra::fs::open_no_follow(&tmp, fs::OpenOptions::new().write(true).create_new(true), false)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        let claimed = written.and_then(|()| fs::hard_link(&tmp, dir.join(format!("{session}.after-{fold}.json"))));
        let _ = fs::remove_file(&tmp);
        match claimed {
            Ok(()) => FoldScore::Recorded,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(FoldScore::AlreadyScored),
            Err(e) => return Err(e),
        }
    } else {
        FoldScore::Unkeyed
    };
    let mut log = fleetd_infra::fs::open_no_follow(&store.join(SCORES_FILE), fs::OpenOptions::new().append(true).create(true), false)?;
    std::io::Write::write_all(&mut log, line.as_bytes())?;
    Ok(outcome)
}

#[cfg(test)]
mod fold_scan_tests {
    use super::*;

    fn boundary(uuid: &str, at: &str) -> String {
        serde_json::json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "uuid": uuid, "timestamp": at}).to_string() + "\n"
    }

    #[test]
    fn a_scan_reads_only_what_was_appended_and_names_own_after_and_first() {
        let dir = std::env::temp_dir().join(format!("g5-foldscan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let t = dir.join("s.jsonl");
        fs::write(&t, "{\"type\":\"user\"}\n").unwrap();
        let asked = fleetd_infra::time::UtcTimestamp::parse_rfc3339("2026-12-12T12:00:00Z").unwrap().as_unix_f64();
        let mut scan = FoldScan::default();
        assert!(scan.read(&t));
        assert_eq!(scan.marks(asked), FoldMarks { fold: None, after: Some(FIRST_FOLD.into()) }, "read whole, no boundary: first");
        let mut f = fs::OpenOptions::new().append(true).open(&t).unwrap();
        std::io::Write::write_all(&mut f, boundary("b-1", "2026-12-12T11:00:00Z").as_bytes()).unwrap();
        let own = boundary("b-2", "2026-12-12T12:00:00.300Z");
        std::io::Write::write_all(&mut f, &own.as_bytes()[..20]).unwrap();
        assert!(scan.read(&t));
        assert_eq!(scan.marks(asked), FoldMarks { fold: None, after: Some("b-1".into()) }, "a half-written line is not read");
        let before = scan.offset;
        std::io::Write::write_all(&mut f, &own.as_bytes()[20..]).unwrap();
        assert!(scan.read(&t));
        assert_eq!(scan.marks(asked), FoldMarks { fold: Some("b-2".into()), after: Some("b-1".into()) });
        assert_eq!(scan.offset, before + own.len() as u64, "only the appended line was read");
        assert_eq!(scan.seen.len(), 2, "each boundary once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_20mb_transcript_is_read_at_most_once_and_within_the_bound() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-foldscan-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let t = dir.join("twenty.jsonl");
        let pad = format!("{}\n", serde_json::json!({"type": "progress", "pad": "p".repeat(4000)}));
        let mut f = fs::File::create(&t).unwrap();
        let mut written = 0u64;
        while written < 20 * 1024 * 1024 {
            f.write_all(pad.as_bytes()).unwrap();
            written += pad.len() as u64;
        }
        drop(f);
        let file_len = fs::metadata(&t).unwrap().len();
        assert!(file_len >= 20 * 1024 * 1024);
        let asked = fleetd_infra::time::UtcTimestamp::parse_rfc3339("2026-12-12T12:00:00Z").unwrap().as_unix_f64();

        // The default bound: the last 16 MiB of a 20 MiB transcript, each byte at most once.
        let mut scan = FoldScan::default();
        let mark = fleetd_infra::proc::thread_read_mark();
        assert!(scan.read_for(&t, asked));
        let read = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert_eq!(scan.window_start, file_len - FOLD_SCAN_BYTES, "only the bounded tail is scanned");
        assert!(read <= FOLD_SCAN_BYTES, "cold read_for read {read} B of a {file_len} B transcript, over the {FOLD_SCAN_BYTES} B bound");
        assert_eq!(scan.marks(asked), FoldMarks { fold: None, after: None }, "a cut tail with no boundary is unknown, not first");

        // A tighter bound (the setting's value): only that tail is read.
        let bound = 2 << 20;
        let mut tight = FoldScan::default();
        let mark = fleetd_infra::proc::thread_read_mark();
        assert!(tight.read_for_bounded(&t, asked, bound));
        let read = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert_eq!(tight.window_start, file_len - bound, "a tighter bound scans only its tail");
        assert!(read <= bound, "bounded read_for read {read} B of a {file_len} B transcript, over the {bound} B bound");
        assert_eq!(tight.marks(asked), FoldMarks { fold: None, after: None });

        // A boundary inside the tighter bound is still found, with the same marks as a full read.
        let with_boundary = dir.join("boundary.jsonl");
        {
            let mut f = fs::File::create(&with_boundary).unwrap();
            let mut written = 0u64;
            while written < 4 * 1024 * 1024 {
                f.write_all(pad.as_bytes()).unwrap();
                written += pad.len() as u64;
            }
            f.write_all(boundary("b-prev", "2026-12-12T11:00:00Z").as_bytes()).unwrap();
            for _ in 0..100 {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let len = fs::metadata(&with_boundary).unwrap().len();
        let asked2 = fleetd_infra::time::UtcTimestamp::parse_rfc3339("2026-12-12T12:00:00Z").unwrap().as_unix_f64();
        let mut oracle = FoldScan::default();
        assert!(oracle.read(&with_boundary));
        let want = oracle.marks(asked2);
        assert_eq!(want.after.as_deref(), Some("b-prev"));
        let mut bounded = FoldScan::default();
        assert!(bounded.read_for_bounded(&with_boundary, asked2, len));
        assert_eq!(bounded.marks(asked2), want, "a bound covering the boundary gives the full read's marks");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_warm_tail_window_is_not_read_again() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-foldscan-warm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let t = dir.join("warm.jsonl");
        let pad = format!("{}\n", serde_json::json!({"type": "progress", "pad": "p".repeat(4000)}));
        {
            let mut f = fs::File::create(&t).unwrap();
            let mut written = 0u64;
            while written < 20 * 1024 * 1024 {
                f.write_all(pad.as_bytes()).unwrap();
                written += pad.len() as u64;
            }
        }
        let file_len = fs::metadata(&t).unwrap().len();
        let asked = fleetd_infra::time::UtcTimestamp::parse_rfc3339("2026-12-12T12:00:00Z").unwrap().as_unix_f64();
        // Another reader (a prompt tail, an attach since) holds the last FOLD_SCAN_BYTES warm.
        fleetd_infra::transcript::read_tail_with(
            &t,
            FOLD_SCAN_BYTES as u64,
            fleetd_infra::transcript::DEFAULT_HOLD_BYTES,
            fleetd_infra::transcript::DEFAULT_VERIFY_BYTES,
            None,
        )
        .unwrap();
        let mut scan = FoldScan::default();
        let mark = fleetd_infra::proc::thread_read_mark();
        assert!(scan.read_for(&t, asked));
        let read = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert_eq!(scan.window_start, file_len - FOLD_SCAN_BYTES, "the same window is scanned, from warm bytes");
        assert_eq!(scan.marks(asked), FoldMarks { fold: None, after: None });
        assert!(
            read < 256 * 1024,
            "warm read_for read {read} B of a {file_len} B transcript (cold reads ~16.5 MiB across the progressive windows)"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod prod_panic_audit2_tests {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn proc_state(pid: u32) -> Option<char> {
        fleetd_infra::proc::process_state_and_starttime(pid)
            .ok()
            .and_then(|(state, _)| state.chars().next())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn audit13_git_dirty_kills_grandchild_group_on_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleet-carry-audit13-to-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("edited.txt");
        std::fs::write(&target, "hello\n").unwrap();
        let grand_file = dir.join("grand.pid");
        let fake_git = dir.join("fake-git.sh");
        std::fs::write(
            &fake_git,
            format!("#!/bin/sh\nsleep 600 &\necho $! > '{}'\nsleep 600\n", grand_file.display()), // both outlast testwait::HANG
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o700)).unwrap();

        // The budget only has to outlast the shell's start, which a busy box delays: the first one that start beats is judged.
        let (dirty, grand_pid) = [250, 5_000, 30_000]
            .into_iter()
            .find_map(|ms| {
                let dirty = super::git_dirty(&fake_git, &target, std::time::Instant::now() + std::time::Duration::from_millis(ms));
                let pid = std::fs::read_to_string(&grand_file).ok()?.trim().parse::<u32>().ok()?;
                Some((dirty, pid))
            })
            .expect("grandchild pid file written");

        let _ = crate::testwait::seen(|| matches!(proc_state(grand_pid), None | Some('Z' | 'X' | 'x')));
        let grand_state = proc_state(grand_pid);
        if !matches!(grand_state, None | Some('Z' | 'X' | 'x')) {
            let _ = std::process::Command::new("kill").args(["-9", &grand_pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!dirty, "timed-out git_dirty must return false");
        assert!(
            matches!(grand_state, None | Some('Z' | 'X' | 'x')),
            "git_dirty leaked alive grandchild pid {grand_pid} past timeout (state={grand_state:?})"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn audit13_git_dirty_bounds_grandchild_holding_stdout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleet-carry-audit13-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("edited.txt");
        std::fs::write(&target, "hello\n").unwrap();
        let grand_file = dir.join("grand.pid");
        let fake_git = dir.join("fake-git-pipe.sh");
        std::fs::write(
            &fake_git,
            format!("#!/bin/sh\nsleep 600 &\necho $! > '{}'\necho ' M edited.txt'\nexit 0\n", grand_file.display()), // outlasts testwait::HANG
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let fg = fake_git.clone();
        let tg = target.clone();
        std::thread::spawn(move || {
            let _ = tx.send(super::git_dirty(&fg, &tg, std::time::Instant::now() + std::time::Duration::from_millis(200)));
        });
        let dirty = match rx.recv_timeout(crate::testwait::HANG) {
            Ok(d) => d,
            Err(_) => {
                if let Some(pid) = std::fs::read_to_string(&grand_file).ok().and_then(|s| s.trim().parse::<u32>().ok()) {
                    let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
                }
                let _ = std::fs::remove_dir_all(&dir);
                panic!("git_dirty blocked past 200ms deadline while 600s grandchild held stdout");
            }
        };
        let grand_pid: Option<u32> = std::fs::read_to_string(&grand_file).ok().and_then(|s| s.trim().parse().ok());
        if let Some(pid) = grand_pid {
            let _ = crate::testwait::seen(|| matches!(proc_state(pid), None | Some('Z' | 'X' | 'x')));
        }
        let grand_state = grand_pid.and_then(proc_state);
        if let Some(pid) = grand_pid {
            if !matches!(grand_state, None | Some('Z' | 'X' | 'x')) {
                let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!dirty, "pipe-timeout git_dirty must return false");
        assert!(
            matches!(grand_state, None | Some('Z' | 'X' | 'x')),
            "git_dirty left grandchild pid {grand_pid:?} alive (state={grand_state:?})"
        );
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn uncommitted_handles_u64_max_budget_without_instant_overflow_panic() {
        let out = uncommitted(&[], 1, Path::new("/bin/true"), u64::MAX);
        assert!(out.is_empty());
    }

    #[test]
    fn git_dirty_disables_hooks_and_system_config() {
        let dir = std::env::temp_dir().join(format!("g5-w2-carry-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("edited.txt");
        std::fs::write(&target, "hello\n").unwrap();
        let log = dir.join("args.log");
        let fake_git = dir.join("fake-git.sh");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\nprintf '%s\\nNOSYS=%s\\n' \"$*\" \"$GIT_CONFIG_NOSYSTEM\" > '{}'\nexit 0\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o700)).unwrap();

        let _ = git_dirty(&fake_git, &target, Instant::now() + Duration::from_secs(5));
        let recorded = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            recorded.contains("core.hooksPath=/dev/null"),
            "git_dirty must pass -c core.hooksPath=/dev/null; got: {recorded}"
        );
        assert!(
            recorded.contains("NOSYS=1"),
            "git_dirty must set GIT_CONFIG_NOSYSTEM=1; got: {recorded}"
        );
    }

    #[test]
    fn render_block_reads_bounded_tail_and_follows_appends_incrementally() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "g5-carry-bounded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.jsonl");
        let pad = format!("{}\n", serde_json::json!({"type": "progress", "pad": "p".repeat(4000)}));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            // Write >1.2 MiB of history before the tail window.
            for _ in 0..320 {
                f.write_all(pad.as_bytes()).unwrap();
            }
            f.write_all(b"{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n").unwrap();
            f.write_all(b"{\"type\":\"user\",\"turnOrigin\":\"human\",\"message\":{\"content\":\"keep this prompt\"}}\n").unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"content\":\"first reply\"}}\n").unwrap();
        }
        let opts = CarryOptions {
            transcript: &path,
            ring: None,
            seat: Some("neon"),
            recover: true,
            git_exe: None,
            git_budget_ms: 1000,
        };
        let budget = 64 * 1024;

        #[cfg(target_os = "linux")]
        let cold_delta = {
            let b = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
            let block = render_block_bounded(&opts, budget).unwrap();
            let d = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(b);
            assert!(block.contains("keep this prompt"), "{block}");
            assert!(block.contains("first reply"), "{block}");
            d
        };
        #[cfg(target_os = "linux")]
        assert!(
            cold_delta < 256 * 1024,
            "cold render_block_bounded(64KiB) on >1.2MiB transcript must read bounded tail bytes (rchar={cold_delta})"
        );

        // Second pass on unchanged transcript reads 0 transcript bytes.
        #[cfg(target_os = "linux")]
        {
            let b = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
            let block2 = render_block_bounded(&opts, budget).unwrap();
            let d = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(b);
            assert!(block2.contains("first reply"));
            assert!(d < 4096, "second pass on unchanged transcript must read 0 transcript bytes (rchar={d})");
        }

        // Appending a new line reads only the appended bytes and reflects the new message.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"content\":\"second appended reply\"}}\n").unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            let b = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
            let block3 = render_block_bounded(&opts, budget).unwrap();
            let d = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(b);
            assert!(block3.contains("second appended reply"), "{block3}");
            assert!(block3.contains("keep this prompt"), "{block3}");
            assert!(d < 8192, "append pass must read only appended bytes (rchar={d})");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod ring_fault_tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("g5-carry-ring-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn body_without_footer(block: &str) -> &str {
        let (body, footer) = block
            .rsplit_once('\n')
            .expect("carry block must carry its trailing transcript command line");
        assert!(
            footer.starts_with("fleet now carry --transcript "),
            "last line must be the transcript command footer: {footer}"
        );
        body
    }

    #[test]
    fn a_malformed_ring_row_is_unknown_working_set_never_a_clean_empty() {
        let d = dir("malformed");
        // Embed both the bg id ("b1", as in random hex temp dirs like t-01a1630b1c) and "UNKNOWN" in the
        // transcript path so negative body assertions stay decoupled from the --transcript footer path.
        let sub = d.join("t-01a1630b1c-UNKNOWN");
        fs::create_dir_all(&sub).unwrap();
        let t = sub.join("s.jsonl");
        fs::write(&t, "{\"type\":\"user\",\"turnOrigin\":\"human\",\"message\":{\"content\":\"keep this\"}}\n").unwrap();
        let ring = d.join("working-set.jsonl");
        let run = |ring: &Path| -> String {
            let opts = CarryOptions { transcript: &t, ring: Some(ring), seat: Some("s"), recover: false, git_exe: None, git_budget_ms: 100 };
            render_block(&opts).unwrap()
        };
        fs::write(&ring, "{\"t\":\"tool\",\"bg\":\"b1\",\"bk\":\"task\"}\nnot json\n").unwrap();
        let block = run(&ring);
        let body = body_without_footer(&block);
        assert!(body.contains("working set UNKNOWN: malformed ring row; no recorded identity trusted"), "{block}");
        assert!(
            !body.contains("background tasks:") && !body.contains("b1"),
            "a malformed ring trusts none of its rows: {block}"
        );
        fs::write(&ring, "{\"t\":42}\n").unwrap();
        let block = run(&ring);
        let body = body_without_footer(&block);
        assert!(body.contains("working set UNKNOWN: malformed ring row"), "a row whose t is no string is malformed: {block}");
        assert!(!body.contains("background tasks:"), "a non-string t row trusts none of its rows: {block}");
        fs::write(&ring, "{\"t\":\"tool\",\"bg\":\"b1\",\"bk\":\"task\"}\n").unwrap();
        let block = run(&ring);
        let body = body_without_footer(&block);
        assert!(!body.contains("UNKNOWN"), "a well-formed ring claims no fault: {block}");
        assert!(body.contains("background tasks: b1 (task)"), "{block}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn g2_fold_scan_read_for_progressive_cached_delta_and_truncation_parity() {
        use std::io::Write as _;
        let d = dir("foldscan-progressive");
        let t = d.join("big-fold.jsonl");
        let pad = format!("{}\n", serde_json::json!({"type": "progress", "pad": "p".repeat(4000)}));
        {
            let mut f = fs::File::create(&t).unwrap();
            // Write >2.5 MiB before the prior compact_boundary so progressive 512 KiB tail read stops early.
            for _ in 0..640 {
                f.write_all(pad.as_bytes()).unwrap();
            }
            let b_prev = serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "isSidechain": false,
                "uuid": "b-prev-1",
                "timestamp": "2026-12-18T12:00:00Z"
            });
            writeln!(f, "{b_prev}").unwrap();
            for _ in 0..20 {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let file_len = fs::metadata(&t).unwrap().len();
        assert!(file_len > 2_500_000);
        let asked_at = fleetd_infra::time::UtcTimestamp::parse_rfc3339("2026-12-18T12:05:00Z")
            .unwrap()
            .as_unix_f64();

        // Oracle: full uncached FoldScan::read.
        let mut oracle = FoldScan::default();
        assert!(oracle.read(&t));
        let want1 = oracle.marks(asked_at);
        assert_eq!(want1, FoldMarks { fold: None, after: Some("b-prev-1".into()) });

        // Progressive cold read stops at 512 KiB window instead of reading all 2.5+ MiB.
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let mut scan = cached_fold_scan(&t);
        assert!(scan.read_for(&t, asked_at));
        let got1 = scan.marks(asked_at);
        save_fold_scan(&t, scan);
        let cold_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert_eq!(got1, want1);
        assert!(
            cold_bytes < 1_000_000,
            "progressive cold read should stop at 512 KiB window, read {cold_bytes} B of {file_len} B"
        );

        // Append own boundary and receipt: cached resume must match a full read.
        let witness = "WITNESS: session=s epoch=e attempt=a sha=123456789abc";
        let wanted = super::fold_receipt(witness).unwrap();
        {
            let mut f = fs::OpenOptions::new().append(true).open(&t).unwrap();
            let b_own = serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "isSidechain": false,
                "uuid": "b-own-2",
                "timestamp": "2026-12-18T12:05:00.200Z"
            });
            writeln!(f, "{b_own}").unwrap();
            let receipt = serde_json::json!({"type":"attachment","attachment":{
                "type":"hook_additional_context","hookEvent":"SessionStart","content":witness
            }});
            writeln!(f, "{receipt}").unwrap();
        }
        let mut full = FoldScan::default();
        assert!(full.read(&t));
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let mut scan2 = cached_fold_scan(&t);
        assert!(scan2.read_for(&t, asked_at));
        let got2 = scan2.marks(asked_at);
        assert_eq!(scan2.receipt, full.receipt);
        assert!(scan2.replay_arrived("b-own-2", &wanted));
        assert!(!scan2.replay_arrived("b-prev-1", &wanted));
        assert!(!scan2.replay_arrived("b-own-2", "other"));
        save_fold_scan(&t, scan2);
        let delta_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r1);
        assert_eq!(got2, FoldMarks { fold: Some("b-own-2".into()), after: Some("b-prev-1".into()) });
        assert!(
            delta_bytes * 10 < file_len,
            "cached append resume must read <1/10 of file ({file_len} B), read {delta_bytes} B"
        );

        // Truncate/replace file: cache invalidates and reports FIRST_FOLD cleanly.
        fs::write(&t, "{\"type\":\"user\"}\n").unwrap();
        let mut scan3 = cached_fold_scan(&t);
        assert!(scan3.read_for(&t, asked_at));
        assert_eq!(scan3.marks(asked_at), FoldMarks { fold: None, after: Some(FIRST_FOLD.into()) });
        assert!(scan3.receipt.is_none());

        let _ = fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod carry_cache_bound_tests {
    use super::*;
    use std::io::Write as _;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "fleet-carry-bound-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_assistant_transcript(path: &Path, payload_bytes: usize, marker: &str) {
        let mut f = fs::File::create(path).unwrap();
        let line = serde_json::json!({
            "type": "assistant",
            "message": { "content": format!("{marker}:{}", "a".repeat(payload_bytes)) }
        });
        writeln!(f, "{line}").unwrap();
    }

    #[test]
    fn carry_cache_bounds_entries_bytes_and_oversized() {
        let d = temp_dir("bounds");
        let max_entries: usize = 64;

        // 1. Entry count cap: 80 distinct small transcripts must not exceed 64 cached entries.
        let small_budget = 64 * 1024;
        for i in 0..80usize {
            let p = d.join(format!("small-{i:03}.jsonl"));
            write_assistant_transcript(&p, 2048, &format!("small-{i}"));
            let opts = CarryOptions {
                transcript: &p,
                ring: None,
                seat: Some("s"),
                recover: true,
                git_exe: None,
                git_budget_ms: 100,
            };
            let out = render_block_bounded(&opts, small_budget).unwrap();
            assert!(out.contains(&format!("small-{i}")));
        }
        {
            let cache = CARRY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            assert!(
                cache.entries.len() <= max_entries,
                "CARRY_CACHE retained {} entries, exceeding cap {max_entries}",
                cache.entries.len()
            );
        }

        // 2. Total byte cap under entry cap: 12 x 2 MiB (~24 MiB > 16 MiB) must evict oldest entries.
        let med_budget = 4 * 1024 * 1024;
        let mut med_keys = Vec::new();
        for i in 0..12usize {
            let p = d.join(format!("med-{i:02}.jsonl"));
            write_assistant_transcript(&p, 2 << 20, &format!("med-{i}"));
            let opts = CarryOptions {
                transcript: &p,
                ring: None,
                seat: Some("s"),
                recover: true,
                git_exe: None,
                git_budget_ms: 100,
            };
            let out = render_block_bounded(&opts, med_budget).unwrap();
            assert!(out.contains(&format!("med-{i}")));
            med_keys.push((p, med_budget));
        }
        {
            let cache = CARRY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            let retained = med_keys.iter().filter(|k| cache.entries.contains_key(*k)).count();
            assert!(
                retained <= 8,
                "CARRY_CACHE retained {retained}/12 x 2 MiB entries (~{} MiB), exceeding 16 MiB byte cap",
                retained * 2
            );
            assert!(
                !cache.entries.contains_key(&med_keys[0]),
                "oldest 2 MiB entry must be evicted when total bytes exceed 16 MiB"
            );
            assert!(
                cache.entries.contains_key(&med_keys[11]),
                "newest 2 MiB entry must remain cached"
            );
        }

        // 3. Oversized single entry (> 4 MiB) renders accurately, is not cached, and does not evict a small entry.
        let keep_p = d.join("keep-small.jsonl");
        write_assistant_transcript(&keep_p, 1024, "keep-small-marker");
        let keep_opts = CarryOptions {
            transcript: &keep_p,
            ring: None,
            seat: Some("s"),
            recover: true,
            git_exe: None,
            git_budget_ms: 100,
        };
        assert!(render_block_bounded(&keep_opts, small_budget).unwrap().contains("keep-small-marker"));

        let huge_p = d.join("huge-5mib.jsonl");
        let huge_budget = 8 << 20;
        write_assistant_transcript(&huge_p, 5 << 20, "huge-marker");
        let huge_opts = CarryOptions {
            transcript: &huge_p,
            ring: None,
            seat: Some("s"),
            recover: true,
            git_exe: None,
            git_budget_ms: 100,
        };
        assert!(render_block_bounded(&huge_opts, huge_budget).unwrap().contains("huge-marker"));
        {
            let cache = CARRY_CACHE.lock().unwrap_or_else(|p| p.into_inner());
            assert!(
                !cache.entries.contains_key(&(huge_p.clone(), huge_budget)),
                "oversized (>4 MiB) entry must not be retained in CARRY_CACHE"
            );
            assert!(
                cache.entries.contains_key(&(keep_p.clone(), small_budget)),
                "oversized entry bypass must not evict existing small cached entries"
            );
        }

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn carry_cache_incremental_append_prunes_rows_outside_scan_window() {
        let d = temp_dir("append-prune");
        let p = d.join("growing.jsonl");
        let scan_bytes: u64 = 64 * 1024;
        {
            let mut f = fs::File::create(&p).unwrap();
            let first = serde_json::json!({
                "type": "user",
                "turnOrigin": "human",
                "message": { "content": "ancient-prompt-outside-window" }
            });
            writeln!(f, "{first}").unwrap();
            let pad = serde_json::json!({
                "type": "assistant",
                "message": { "content": format!("chunk1:{}", "x".repeat(40 * 1024)) }
            });
            writeln!(f, "{pad}").unwrap();
        }
        let opts = CarryOptions {
            transcript: &p,
            ring: None,
            seat: Some("s"),
            recover: true,
            git_exe: None,
            git_budget_ms: 100,
        };
        let first_block = render_block_bounded(&opts, scan_bytes).unwrap();
        assert!(first_block.contains("ancient-prompt-outside-window"));

        // Append two 40 KiB chunks (each <= 64 KiB scan_bytes so incremental follow runs both times).
        // After both appends, file_len > 120 KiB and the first line is strictly outside the 64 KiB tail.
        for tag in ["chunk2", "chunk3"] {
            let mut f = fs::OpenOptions::new().append(true).open(&p).unwrap();
            let chunk = serde_json::json!({
                "type": "assistant",
                "message": { "content": format!("{tag}:{}", "y".repeat(40 * 1024)) }
            });
            writeln!(f, "{chunk}").unwrap();
            let block = render_block_bounded(&opts, scan_bytes).unwrap();
            assert!(block.contains(tag));
        }

        let final_block = render_block_bounded(&opts, scan_bytes).unwrap();
        assert!(final_block.contains("chunk3"), "newest chunk must be present");
        assert!(
            !final_block.contains("ancient-prompt-outside-window"),
            "incremental append must prune rows that slid outside scan_bytes instead of retaining them forever"
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn recover_reverse_scan_stops_at_boundary_and_upgrades_for_non_recover() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "g5-carry-rev-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.jsonl");
        let pad = format!("{}\n", serde_json::json!({"type": "progress", "pad": "p".repeat(4000)}));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(b"{\"type\":\"user\",\"turnOrigin\":\"human\",\"message\":{\"content\":\"pre-boundary-owner\"}}\n").unwrap();
            for _ in 0..1300 {
                f.write_all(pad.as_bytes()).unwrap();
            }
            f.write_all(b"{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n").unwrap();
            f.write_all(b"{\"type\":\"user\",\"turnOrigin\":\"human\",\"message\":{\"content\":\"post-boundary-owner\"}}\n").unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"content\":\"post-boundary-reply\"}}\n").unwrap();
        }
        let rec_opts = CarryOptions {
            transcript: &path,
            ring: None,
            seat: Some("neon"),
            recover: true,
            git_exe: None,
            git_budget_ms: 1000,
        };
        let budget = 8 * 1024 * 1024;

        #[cfg(target_os = "linux")]
        {
            let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            let block = render_block_bounded(&rec_opts, budget).unwrap();
            let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
            assert!(block.contains("post-boundary-owner") && block.contains("post-boundary-reply"), "{block}");
            assert!(!block.contains("pre-boundary-owner"), "{block}");
            assert!(
                d < 2 * 1024 * 1024,
                "cold --recover with boundary near EOF must stop after initial reverse chunk (rchar={d})"
            );
        }

        let pre_opts = CarryOptions { recover: false, ..rec_opts };
        let pre_block = render_block_bounded(&pre_opts, budget).unwrap();
        assert!(pre_block.contains("pre-boundary-owner"), "{pre_block}");
        assert!(!pre_block.contains("post-boundary-owner"), "{pre_block}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
