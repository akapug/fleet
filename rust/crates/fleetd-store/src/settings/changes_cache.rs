//! All four settings-ledger readers (`settings stale`, `settings history`, `swings::read_rows`,
//! and `products_write::read_readback_rows`) previously streamed the entire ~3.2 MiB + ~1.8 MiB
//! ledgers from byte 0 on every call. This cache keeps one compact, heap-bounded parsed snapshot
//! per ledger path, validated on `(dev, ino, stamp, read_to, 64B head/tail probes)` with symlink-
//! safe `open_no_follow` reads and `O(appended bytes)` tail scanning on growth.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek as _, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::filecache::{meta_stamp, FileStamp};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::UtcTimestamp;

use super::timed;
use super::val::{self, Value};

const CHANGES_CACHE_CAP: usize = 8;
const CHANGES_CACHE_MAX_BYTES: usize = 16 << 20;
const CHANGES_CACHE_MAX_FILE_BYTES: usize = 12 << 20;
const PROBE_BYTES: usize = 64;

#[derive(Clone, Default)]
struct FileCursor {
    stamp: FileStamp,
    read_to: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
}

pub(super) fn format_until(v: Option<&Value>) -> String {
    match v {
        Some(Value::Str(s)) if !s.is_empty() => format!(" until {s}"),
        Some(v @ (Value::Float(_) | Value::Int(_))) => val::as_f64(v)
            .and_then(timed::format_iso)
            .map(|s| format!(" until {s}"))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

pub(super) fn readback_credited(phase: &str, obj: &Value) -> bool {
    let overlap_empty = match obj.get("overlap") {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        _ => false,
    };
    let in_force_ok = matches!(
        obj.get("in_force"),
        None | Some(Value::Null) | Some(Value::Bool(true))
    );
    phase == "after" && overlap_empty && in_force_ok
}

#[derive(Clone)]
pub(super) struct LatestWrite {
    pub at: f64,
    pub ts: String,
    pub who: String,
    pub why: String,
}

#[derive(Clone)]
pub(super) struct HistoryItem {
    pub key: String,
    pub ts: String,
    pub product: Option<String>,
    pub op: String,
    pub readback: bool,
    pub who: String,
    pub why: String,
    pub until: String,
    pub change_str: String,
}

impl HistoryItem {
    pub(super) fn format_line(&self, default_prod: &str) -> String {
        let prod = self.product.as_deref().unwrap_or(default_prod);
        if self.change_str.is_empty() {
            format!("{}  {prod}  {} {}{} by {}: {}", self.ts, self.op, self.key, self.until, self.who, self.why)
        } else {
            format!(
                "{}  {prod}  {} {}: {}{} by {}: {}",
                self.ts, self.op, self.key, self.change_str, self.until, self.who, self.why
            )
        }
    }

    fn approx_bytes(&self) -> usize {
        160 + self.key.len()
            + self.ts.len()
            + self.product.as_ref().map_or(0, String::len)
            + self.op.len()
            + self.who.len()
            + self.why.len()
            + self.until.len()
            + self.change_str.len()
    }
}

#[derive(Clone)]
pub(super) struct CachedReadback {
    pub ts: String,
    pub phase: String,
    pub was: Value,
    pub new: Value,
    pub credited: bool,
}

#[derive(Clone, Default)]
pub(super) struct CachedChanges {
    cursor: FileCursor,
    approx_bytes: usize,
    pub latest_writes: HashMap<String, LatestWrite>,
    pub history: Vec<HistoryItem>,
    pub change_rows_by_key: HashMap<String, Vec<(String, String)>>,
    pub readbacks_by_key: HashMap<String, Vec<CachedReadback>>,
}

impl CachedChanges {
    fn fold_trimmed_line(&mut self, trimmed: &str) {
        if trimmed.is_empty() {
            return;
        }
        let Ok(obj) = val::loads_strict(trimmed) else {
            return;
        };
        let str_of = |a: &str, b: &str| {
            obj.get(a)
                .and_then(Value::as_str)
                .or_else(|| obj.get(b).and_then(Value::as_str))
        };
        let rkey = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("");
        let phase_raw = obj.get("phase").and_then(Value::as_str);
        let op_raw = str_of("op", "action");
        let readback = op_raw == Some("readback");
        let refused = if phase_raw == Some("refused") { " REFUSED" } else { "" };
        let phase_suffix = phase_raw
            .filter(|p| readback && !p.is_empty())
            .map(|p| format!(" {p}"))
            .unwrap_or_default();
        let op = format!("{}{phase_suffix}{refused}", op_raw.unwrap_or("set"));
        let who = str_of("who", "by").unwrap_or("unknown");
        let why = str_of("why", "because").unwrap_or("");
        let until = format_until(obj.get("until"));
        let change_pair = obj.get("change").and_then(val::as_list);
        let change_str = match change_pair {
            Some([old_v, new_v]) => format!("{} -> {}", val::repr_py(old_v), val::repr_py(new_v)),
            _ => String::new(),
        };

        let item = HistoryItem {
            key: rkey.to_string(),
            ts: ts.to_string(),
            product: obj.get("product").and_then(Value::as_str).map(str::to_string),
            op,
            readback,
            who: who.to_string(),
            why: why.to_string(),
            until,
            change_str,
        };
        self.approx_bytes = self.approx_bytes.saturating_add(item.approx_bytes());
        self.history.push(item);

        // `settings stale`: latest non-refused, non-readback row with a parseable timestamp.
        if !rkey.is_empty() && phase_raw != Some("refused") && obj.get("op").and_then(Value::as_str) != Some("readback")
        {
            if let Some(at) = UtcTimestamp::parse_rfc3339(ts)
                .or_else(|| UtcTimestamp::parse_iso_utc(ts))
                .map(UtcTimestamp::as_unix_f64)
            {
                let wrote = LatestWrite {
                    at,
                    ts: ts.to_string(),
                    who: str_of("who", "by").unwrap_or("").to_string(),
                    why: str_of("why", "because").unwrap_or("").to_string(),
                };
                if !self.latest_writes.contains_key(rkey) {
                    self.approx_bytes = self
                        .approx_bytes
                        .saturating_add(96 + rkey.len() + wrote.ts.len() + wrote.who.len() + wrote.why.len());
                }
                self.latest_writes.insert(rkey.to_string(), wrote);
            }
        }

        // `swings::read_rows`: rows carrying a `change` list, grouped by `key`.
        if !rkey.is_empty() && change_pair.is_some() {
            self.approx_bytes = self.approx_bytes.saturating_add(64 + ts.len() + trimmed.len());
            self.change_rows_by_key
                .entry(rkey.to_string())
                .or_default()
                .push((ts.to_string(), trimmed.to_string()));
        }

        // `products_write::read_readback_rows`: readback rows carrying `phase` and `[was, new]`.
        if readback && !rkey.is_empty() {
            if let (Some(phase), Some([was, new])) = (phase_raw, change_pair) {
                let credited = readback_credited(phase, &obj);
                self.approx_bytes = self.approx_bytes.saturating_add(128 + ts.len() + phase.len());
                self.readbacks_by_key
                    .entry(rkey.to_string())
                    .or_default()
                    .push(CachedReadback {
                        ts: ts.to_string(),
                        phase: phase.to_string(),
                        was: was.clone(),
                        new: new.clone(),
                        credited,
                    });
            }
        }
    }
}

pub(super) enum LedgerErr {
    NotRegular,
    Io(std::io::Error),
}

pub(super) enum LedgerRead {
    Absent,
    Cached(Arc<CachedChanges>),
    TooLarge,
}

#[derive(Default)]
struct CacheState {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, (u64, Arc<CachedChanges>)>,
}

fn cache() -> &'static Mutex<CacheState> {
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "store.settings.changes_cache",
                "settings/changes_cache.rs:CACHE",
                "CHANGES_CACHE_CAP",
            )
            .bound(CHANGES_CACHE_CAP)
            .bound_bytes(CHANGES_CACHE_MAX_BYTES as u64);
            let Some(m) = CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            match fleetd_infra::heap::peek(m) {
                Ok(g) => Some(vec![r.entries(g.entries.len()).bytes(g.total_bytes as u64).estimate()]),
                Err(why) => Some(vec![r.skipped(why)]),
            }
        });
        Mutex::new(CacheState::default())
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorMatch {
    Unchanged,
    Append,
    Reset,
}

fn read_probes(file: &File, read_to: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let take = (read_to as usize).min(PROBE_BYTES);
    if take == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; take];
    #[cfg(unix)]
    file.read_exact_at(&mut head, 0)?;
    if read_to <= PROBE_BYTES as u64 {
        return Ok((head.clone(), head));
    }
    let mut tail = vec![0u8; take];
    #[cfg(unix)]
    file.read_exact_at(&mut tail, read_to - take as u64)?;
    Ok((head, tail))
}

fn match_cursor(file: &File, cur: &FileCursor, post_stamp: FileStamp) -> CursorMatch {
    if cur.read_to == 0 || cur.stamp.dev != post_stamp.dev || cur.stamp.ino != post_stamp.ino {
        return CursorMatch::Reset;
    }
    if post_stamp.len < cur.read_to {
        return CursorMatch::Reset;
    }
    if post_stamp.len == cur.read_to && post_stamp != cur.stamp {
        return CursorMatch::Reset;
    }
    let ok = read_probes(file, cur.read_to)
        .ok()
        .is_some_and(|(h, t)| h == cur.head_probe && t == cur.tail_probe);
    if !ok {
        return CursorMatch::Reset;
    }
    if post_stamp.len == cur.read_to {
        CursorMatch::Unchanged
    } else {
        CursorMatch::Append
    }
}

fn store_entry(path: PathBuf, entry: Arc<CachedChanges>) {
    let bytes = entry.approx_bytes;
    let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, old)) = g.entries.remove(&path) {
        g.total_bytes = g.total_bytes.saturating_sub(old.approx_bytes);
    }
    while g.entries.len() >= CHANGES_CACHE_CAP || g.total_bytes.saturating_add(bytes) > CHANGES_CACHE_MAX_BYTES {
        let Some(oldest) = g
            .entries
            .iter()
            .min_by_key(|(_, (t, _))| *t)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some((_, old)) = g.entries.remove(&oldest) {
            g.total_bytes = g.total_bytes.saturating_sub(old.approx_bytes);
        }
    }
    g.tick = g.tick.wrapping_add(1);
    let tick = g.tick;
    g.total_bytes = g.total_bytes.saturating_add(bytes);
    g.entries.insert(path, (tick, entry));
}

fn evict_entry(path: &Path) {
    let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, old)) = g.entries.remove(path) {
        g.total_bytes = g.total_bytes.saturating_sub(old.approx_bytes);
    }
}

/// Load `path`'s incrementally cached `settings-changes.jsonl` state.
///
/// Always fails closed on symlinks and non-regular files (`open_no_follow` + `is_file()`).
/// Returns `LedgerRead::TooLarge` if valid parsed rows exceed `CHANGES_CACHE_MAX_FILE_BYTES`,
/// letting callers stream directly without breaching heap bounds.
pub(super) fn load(path: &Path) -> Result<LedgerRead, LedgerErr> {
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            let (s, settled) = meta_stamp(&m);
            (Some(s), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_entry(path);
            return Ok(LedgerRead::Absent);
        }
        _ => (None, false),
    };

    let existing = {
        let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
        g.tick = g.tick.wrapping_add(1);
        let tick = g.tick;
        g.entries.get_mut(path).map(|(t, e)| {
            *t = tick;
            Arc::clone(e)
        })
    };

    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.cursor.stamp == stamp {
            return Ok(LedgerRead::Cached(Arc::clone(cached)));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_entry(path);
            return Ok(LedgerRead::Absent);
        }
        Err(e) => {
            evict_entry(path);
            return Err(LedgerErr::Io(e));
        }
    };
    let meta = file.metadata().map_err(LedgerErr::Io)?;
    if !meta.is_file() {
        evict_entry(path);
        return Err(LedgerErr::NotRegular);
    }
    let (post_stamp, _) = meta_stamp(&meta);

    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match match_cursor(&file, &cached.cursor, post_stamp) {
            CursorMatch::Unchanged => return Ok(LedgerRead::Cached(Arc::clone(cached))),
            CursorMatch::Append => {
                let off = cached.cursor.read_to;
                ((**cached).clone(), off)
            }
            CursorMatch::Reset => (CachedChanges::default(), 0),
        },
        None => (CachedChanges::default(), 0),
    };

    file.seek(SeekFrom::Start(start_off)).map_err(LedgerErr::Io)?;
    let mut too_large = false;
    let mut tail_unterminated: Option<String> = None;
    let mut lines = fleetd_infra::lines::Lines::new(&file, start_off);
    loop {
        match lines.next_line() {
            Ok(Some(line)) => {
                let end_off = line.at.saturating_add(line.len);
                let text = String::from_utf8_lossy(line.bytes());
                let trimmed = text.trim();
                if line.terminated {
                    entry.cursor.read_to = end_off;
                    entry.fold_trimmed_line(trimmed);
                    if entry.approx_bytes > CHANGES_CACHE_MAX_FILE_BYTES {
                        too_large = true;
                        break;
                    }
                } else if !trimmed.is_empty() {
                    tail_unterminated = Some(trimmed.to_string());
                }
            }
            Ok(None) => break,
            Err(e) => {
                evict_entry(path);
                return Err(LedgerErr::Io(e));
            }
        }
    }
    if too_large {
        evict_entry(path);
        return Ok(LedgerRead::TooLarge);
    }

    let (head_probe, tail_probe) = read_probes(&file, entry.cursor.read_to).map_err(LedgerErr::Io)?;
    entry.cursor.stamp = post_stamp;
    entry.cursor.head_probe = head_probe;
    entry.cursor.tail_probe = tail_probe;

    let cached = Arc::new(entry);
    store_entry(path.to_path_buf(), Arc::clone(&cached));

    if let Some(last) = tail_unterminated {
        let mut with_tail = (*cached).clone();
        with_tail.fold_trimmed_line(&last);
        return Ok(LedgerRead::Cached(Arc::new(with_tail)));
    }
    Ok(LedgerRead::Cached(cached))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Write as _;
    use crate::settings::catalog::Catalog;
    use crate::settings::products::Product;
    use crate::settings::swings;

    fn append_row(f: &mut std::fs::File, ts: &str, key: &str, old_v: i64, new_v: i64, why: &str) {
        let row = serde_json::json!({
            "ts": ts,
            "product": "fleet",
            "op": "set",
            "key": key,
            "change": [old_v, new_v],
            "who": "tester",
            "why": why,
        });
        writeln!(f, "{row}").unwrap();
    }

    #[test]
    fn changes_ledger_warm_and_incremental_reads_stay_bounded() {
        let dir = std::env::temp_dir().join(format!("g5-changes-cache-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::json!({"console.chat_rooms_shown": 17}).to_string(),
        )
        .unwrap();

        let ledger = dir.join("settings-changes.jsonl");
        let pad = format!("pad-{}", "w".repeat(900));
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for i in 0..3200i64 {
                let ts = format!("2026-12-01T10:{:02}:{:02}Z", (i / 60) % 60, i % 60);
                append_row(&mut f, &ts, &format!("other.key.{i}"), i, i + 1, &pad);
            }
            append_row(&mut f, "2026-12-01T12:00:00Z", "console.chat_rooms_shown", 10, 17, "trial temporary override");
            append_row(&mut f, "2026-12-01T12:01:00Z", "console.chat_rooms_shown", 17, 10, "back to 10");
            append_row(&mut f, "2026-12-01T12:02:00Z", "console.chat_rooms_shown", 10, 17, "trial temporary override again");
        }
        let file_len = std::fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 3_000_000, "fixture must exceed 3 MiB (got {file_len})");

        let product = Product::fleet(&dir, None, Catalog::shipped_fleet());
        let now = 1_798_000_000.0;

        let cold_stale = product.stale_lines(None, now);
        let cold_hist = product.history_lines(Some("console.chat_rooms_shown"), None);
        let cold_swings = swings::returns(&product, "console.chat_rooms_shown");
        assert!(cold_stale.iter().any(|l| l.contains("console.chat_rooms_shown")), "{cold_stale:?}");
        assert_eq!(cold_hist.len(), 4, "{cold_hist:?}");
        assert_eq!(cold_swings.len(), 2, "{cold_swings:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..4 {
            assert_eq!(product.stale_lines(None, now), cold_stale);
            assert_eq!(product.history_lines(Some("console.chat_rooms_shown"), None), cold_hist);
            assert_eq!(swings::returns(&product, "console.chat_rooms_shown").len(), 2);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 128 * 1024,
            "12 warm settings ledger calls over {file_len}-byte file read {warm_rchar} B (must be < 128 KiB)"
        );

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&ledger).unwrap();
            append_row(&mut f, "2026-12-01T12:03:00Z", "console.chat_rooms_shown", 17, 10, "permanent setting");
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after_hist = product.history_lines(Some("console.chat_rooms_shown"), None);
        let after_swings = swings::returns(&product, "console.chat_rooms_shown");
        let after_stale = product.stale_lines(None, now);
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(after_hist.len(), 5, "{after_hist:?}");
        assert_eq!(after_swings.len(), 3, "{after_swings:?}");
        assert!(!after_stale.iter().any(|l| l.contains("console.chat_rooms_shown")), "{after_stale:?}");
        assert!(inc_rchar < 64 * 1024, "incremental append read {inc_rchar} B (must be < 64 KiB)");

        std::fs::write(&ledger, "").unwrap();
        let after_trunc = product.history_lines(Some("console.chat_rooms_shown"), None);
        assert_eq!(after_trunc.len(), 1, "truncated ledger must show 0 rows: {after_trunc:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
