//! Incremental stat-keyed reader of the kept client's NO ANSWER ledger (`fleetd-front/hooks-unanswered.jsonl`).
//!
//! Shared between the stack's routes layer (`fleetd-front`) and the console so both read one count
//! without rereading unchanged bytes.

use crate::backing::open_read;
use fleetd_infra::fs::{fadvise_dontneed_range, COLD_FADVISE_BYTES};
use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const UNANSWERED_CAP: u64 = 2 << 20;
const UNANSWERED_FILE: &str = "fleetd-front/hooks-unanswered.jsonl";
const TAIL_CACHE_MAX_FILES: usize = 64;
const TAIL_CACHE_MAX_BYTES: usize = 16 << 20;
const TAIL_PROBE_BYTES: usize = 64;

/// The words a NO ANSWER row's `detail` carries when the kept client's socket read or write gave up.
pub const SOCKET_TIMEOUT: &str = "i/o timeout";

pub const CLIENT_REFUSED: &str = "client_refused";

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[derive(Clone, Debug)]
struct UnansweredRow {
    line_start: u64,
    ts_ms: f64,
    is_verb: bool,
    answered_by_python: bool,
    event: String,
    why: String,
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

#[derive(Default)]
struct TailRows {
    lines: VecDeque<UnansweredRow>,
    trailing: Option<UnansweredRow>,
}

impl TailRows {
    fn approx_bytes(&self) -> usize {
        let extra_cap = self
            .lines
            .capacity()
            .saturating_sub(self.lines.len())
            .saturating_mul(std::mem::size_of::<UnansweredRow>());
        let used: usize = self
            .lines
            .iter()
            .map(UnansweredRow::approx_bytes)
            .fold(0, usize::saturating_add);
        used.saturating_add(extra_cap)
            .saturating_add(self.trailing.as_ref().map_or(0, UnansweredRow::approx_bytes))
    }

    fn append_from(&mut self, mut other: Self) {
        self.lines.append(&mut other.lines);
        self.trailing = other.trailing;
    }

    fn trim_to_cap(&mut self, file_len: u64, cap: u64) {
        if file_len <= cap {
            return;
        }
        let keep_floor = file_len.saturating_sub(cap).saturating_add(1);
        while self.lines.front().is_some_and(|r| r.line_start < keep_floor) {
            self.lines.pop_front();
        }
        if self.trailing.as_ref().is_some_and(|r| r.line_start < keep_floor) {
            self.trailing = None;
        }
    }
}

struct TailCacheEntry {
    dev: u64,
    ino: u64,
    offset: u64,
    file_len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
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
struct UnansweredTailCache {
    tick: u64,
    bytes: usize,
    entries: HashMap<PathBuf, TailCacheEntry>,
}

impl UnansweredTailCache {
    fn remove_key(&mut self, key: &Path) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_over_budget(&mut self, keep: Option<&Path>) {
        while self.entries.len() > TAIL_CACHE_MAX_FILES || self.bytes > TAIL_CACHE_MAX_BYTES {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| keep.is_none_or(|kept| k.as_path() != kept))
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

    fn insert_entry(&mut self, key: PathBuf, mut entry: TailCacheEntry) {
        entry.recompute_approx_bytes(&key);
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

static UNANSWERED_TAIL_CACHE: OnceLock<Mutex<UnansweredTailCache>> = OnceLock::new();

fn unanswered_tail_cache_census() -> fleetd_infra::heap::Reading {
    let base = fleetd_infra::heap::Reading::new(
        "console.unanswered.tails",
        "unanswered.rs:UNANSWERED_TAIL_CACHE",
        "incremental parsed tail cache for the unanswered ledger",
    )
    .bound(TAIL_CACHE_MAX_FILES)
    .bound_bytes(TAIL_CACHE_MAX_BYTES as u64);
    match UNANSWERED_TAIL_CACHE.get() {
        Some(lock) => base.read(lock, |r, c| r.entries(c.entries.len()).bytes(c.bytes as u64)),
        None => base.entries(0).bytes(0),
    }
}

fn tail_cache() -> &'static Mutex<UnansweredTailCache> {
    UNANSWERED_TAIL_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![unanswered_tail_cache_census()]));
        Mutex::new(UnansweredTailCache::default())
    })
}

fn evict_tail(path: &Path) {
    if let Some(lock) = UNANSWERED_TAIL_CACHE.get() {
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove_key(path);
    }
}

/// The one workspace stamp ([`FileStamp`]): dev, ino, len, mtime and ctime all carried.
fn tail_meta_stamp(meta: &std::fs::Metadata) -> FileStamp {
    FileStamp::from_meta(meta)
}

/// Whether a `hooks-unanswered.jsonl` `event` names a CLI verb (`fleet ...` or `fab ...`), not a hook.
pub(crate) fn is_cli_verb_event(ev: &str) -> bool {
    ev.starts_with("fleet ") || ev.starts_with("fab ")
}

fn parse_unanswered_line(line: &str, line_start: u64) -> Option<UnansweredRow> {
    let r = serde_json::from_str::<Value>(line).ok()?;
    let ts_ms = r.get("ts").and_then(Value::as_f64)?;
    let ev = r.get("event").and_then(Value::as_str).unwrap_or_default();
    let is_verb = is_cli_verb_event(ev);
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

struct ParsedTailChunk {
    rows: TailRows,
    next_offset: u64,
    skip_until_nl: bool,
}

fn parse_tail_chunk(buf: &[u8], seek_off: u64, skip_first_line: bool) -> ParsedTailChunk {
    let (slice, base_off) = if skip_first_line {
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => (&buf[nl + 1..], seek_off.saturating_add(nl as u64).saturating_add(1)),
            None => {
                return ParsedTailChunk {
                    rows: TailRows::default(),
                    next_offset: seek_off.saturating_add(buf.len() as u64),
                    skip_until_nl: true,
                };
            }
        }
    } else {
        (buf, seek_off)
    };

    let mut rows = TailRows::default();
    let push_line = |rows: &mut TailRows, raw: &[u8], line_start: u64, is_trailing: bool| {
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        let text = String::from_utf8_lossy(trimmed);
        if let Some(parsed) = parse_unanswered_line(&text, line_start) {
            if is_trailing {
                rows.trailing = Some(parsed);
            } else {
                rows.lines.push_back(parsed);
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
    visit: impl FnOnce(&TailRows, u64) -> R,
) -> Result<R, String> {
    let key = path.to_path_buf();
    let smeta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            evict_tail(path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    if !smeta.file_type().is_file() {
        evict_tail(path);
        return match open_read(path) {
            Ok(_) => Err(format!("{}: not a regular file", path.display())),
            Err(e) => Err(format!("{}: {e}", path.display())),
        };
    }
    let sstamp = tail_meta_stamp(&smeta);

    let candidate = {
        let mut guard = tail_cache().lock().unwrap_or_else(|p| p.into_inner());
        let is_hit = guard.entries.get(&key).is_some_and(|e| {
            e.dev == sstamp.dev
                && e.ino == sstamp.ino
                && e.file_len == sstamp.len
                && e.mtime == sstamp.mtime
                && e.mtime_nsec == sstamp.mtime_nsec
                && e.ctime == sstamp.ctime
                && e.ctime_nsec == sstamp.ctime_nsec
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
            evict_tail(path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let fmeta = match file.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            evict_tail(path);
            return Err(format!("{}: not a regular file", path.display()));
        }
        Err(e) => {
            evict_tail(path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let fstamp = tail_meta_stamp(&fmeta);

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
                let chunk = parse_tail_chunk(delta, cand.offset, cand.skip_until_nl);
                let new_probe = probe_slice(&buf, read_start, chunk.next_offset);

                let mut guard = tail_cache().lock().unwrap_or_else(|p| p.into_inner());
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
                        entry.ctime = fstamp.ctime;
                        entry.ctime_nsec = fstamp.ctime_nsec;
                        entry.mtime = fstamp.mtime;
                        entry.mtime_nsec = fstamp.mtime_nsec;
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
    let chunk = parse_tail_chunk(&buf, start, cut);
    let out = visit(&chunk.rows, actual_end);

    if actual_end == fstamp.len {
        let tail_probe = probe_slice(&buf, start, chunk.next_offset);
        let entry = TailCacheEntry {
            dev: fstamp.dev,
            ino: fstamp.ino,
            offset: chunk.next_offset,
            file_len: fstamp.len,
            mtime: fstamp.mtime,
            mtime_nsec: fstamp.mtime_nsec,
            ctime: fstamp.ctime,
            ctime_nsec: fstamp.ctime_nsec,
            tail_probe,
            cap,
            skip_until_nl: chunk.skip_until_nl,
            rows: chunk.rows,
            last_used: 0,
            approx_bytes: 0,
        };
        let mut guard = tail_cache().lock().unwrap_or_else(|p| p.into_inner());
        guard.insert_entry(key, entry);
    } else {
        evict_tail(path);
    }
    Ok(out)
}

fn never_written(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn read_unanswered(path: &Path, now: f64) -> Value {
    let mut rows: Vec<UnansweredRow> = Vec::new();
    let mut files = Vec::new();
    let older = PathBuf::from(format!("{}.1", path.display()));
    let cutoff = now - 3600.0;
    let never = never_written(path) && never_written(&older) && path.parent().is_some_and(Path::is_dir);
    for (i, p) in [path.to_path_buf(), older].iter().enumerate() {
        let (size, first) = match read_cached_tail(p, UNANSWERED_CAP, |cached, size| {
            let mut first: Option<f64> = None;
            for r in cached.lines.iter().chain(cached.trailing.iter()) {
                let t = r.ts_ms / 1000.0;
                first = Some(first.map_or(t, |f| f.min(t)));
                if t >= cutoff && r.why != CLIENT_REFUSED {
                    rows.push(r.clone());
                }
            }
            (size, first)
        }) {
            Ok(res) => res,
            // Neither file was ever written, in a folder that is there: no call has gone unanswered. A rotated `.1`
            // with no current file was written once, so that stays unread.
            Err(_) if i == 0 && never => break,
            Err(e) if i == 0 => {
                return json!({"state": "UNKNOWN", "why": format!("the NO ANSWER ledger unread: {e}")});
            }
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
        win.insert(
            label.into(),
            json!({
                "all": rs.len(),
                "hooks": hooks.len(),
                "verbs": verbs.len(),
                "hooks_python_label": hooks.iter().filter(|r| r.answered_by_python).count(),
                "hooks_by_why": top(&hooks, |r| r.why.as_str()),
                "verbs_by_event": top(&verbs, |r| r.event.as_str()),
                "all_by_why": top(&rs, |r| r.why.as_str()),
                "verb_timeouts": verbs
                    .iter()
                    .filter_map(|r| Some(json!([r.ts_ms, r.event, r.timed_out.as_deref()?])))
                    .collect::<Vec<_>>(),
            }),
        );
    }
    let newest = rows
        .iter()
        .map(|r| r.ts_ms)
        .fold(None, |m: Option<f64>, t| Some(m.map_or(t, |x| x.max(t))));
    json!({
        "windows": win,
        "files": files,
        "newest_epoch": newest.map(|t| t / 1000.0),
        "basis": format!(
            "rows of {} (the kept client's NO ANSWER ledger; .1 read only when the hour reaches past the current file) by row ts",
            path.display()
        ),
    })
}

/// The NO ANSWER ledger's last hour under `global`, for the stack's routes layer and console readers.
pub fn unanswered_at(global: &Path, now: f64) -> Value {
    read_unanswered(&global.join(UNANSWERED_FILE), now)
}

#[cfg(test)]
mod never_written_tests {
    use super::*;

    /// danger: false-green: a ledger that was written and is gone, or does not read, is never a quiet hour.
    #[test]
    fn a_ledger_never_written_counts_none_and_a_lost_one_is_still_told() {
        let dir = std::env::temp_dir().join(format!("fleetd-unanswered-never-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_798_000_000.0;
        assert_eq!(read_unanswered(&dir.join("gone/l.jsonl"), now)["state"], "UNKNOWN", "no folder to write it in");
        std::fs::create_dir_all(&dir).unwrap();
        let fresh = read_unanswered(&dir.join("l.jsonl"), now);
        assert_eq!((&fresh["windows"]["m60"]["verbs"], &fresh["state"]), (&json!(0), &Value::Null), "{fresh}");
        std::fs::write(dir.join("l.jsonl.1"), "").unwrap();
        assert_eq!(read_unanswered(&dir.join("l.jsonl"), now)["state"], "UNKNOWN", "it was written once");
        std::fs::create_dir_all(dir.join("m.jsonl")).unwrap();
        assert_eq!(read_unanswered(&dir.join("m.jsonl"), now)["state"], "UNKNOWN", "it does not read");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_refused_rows_are_excluded_while_real_no_answers_still_count() {
        let dir = std::env::temp_dir().join(format!("fleetd-unanswered-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hooks-unanswered.jsonl");
        let (now, ts) = (1_798_342_000.0, 1_798_341_990_000.0);
        let r1 = json!({"event": "fleet chat search", "ts": ts, "why": "client_refused", "detail": "no seat key", "waited_ms": 0});
        let r2 = json!({"event": "PreToolUse", "ts": ts, "why": "client_refused", "seat": "alpha", "waited_ms": 0});
        std::fs::write(&path, format!("{r1}\n{r2}\n")).unwrap();
        let z = read_unanswered(&path, now);
        assert_eq!((&z["windows"]["m60"]["all"], &z["windows"]["m60"]["verbs"], &z["windows"]["m60"]["hooks"]), (&json!(0), &json!(0), &json!(0)), "{z}");
        let v = json!({"event": "fleet chat search", "ts": ts + 1000.0, "why": "route_no_answer", "detail": "read: EOF"});
        let h = json!({"event": "PreToolUse", "ts": ts + 2000.0, "why": "hook_unavailable", "seat": "alpha"});
        std::fs::write(&path, format!("{r1}\n{r2}\n{v}\n{h}\n")).unwrap();
        let m = read_unanswered(&path, now);
        assert_eq!((&m["windows"]["m60"]["all"], &m["windows"]["m60"]["verbs"], &m["windows"]["m60"]["hooks"]), (&json!(2), &json!(1), &json!(1)), "{m}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
