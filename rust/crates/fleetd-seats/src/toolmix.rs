//! The file is `<root>/<seat_tools.dir>/<key>.json` (`key` the seat lowercased when it is a seat token, as the mood
//! files key it): `{"v": 1, "seat", "bucket_s", "buckets": [[start, tools, pa, grep, auto], ...]}`, one row per
//! `seat_tools.bucket_s` that has a call, none older than `seat_tools.window_s`. `auto` counts fleet's OWN
//! edit_check runs (edit_check.command executions, `note_check`) — never the seat's choice, so they sit in their
//! own column apart from `pa`. Rows written before the column existed carry four numbers and still read (auto 0);
//! readers that know only four ignore the fifth, so both directions stay compatible at `v` 1. [`note`] is the writer (fleetd-hooks
//! settle/record.rs, once the call's counters committed): one bounded read of at most window/bucket rows, one bump, one
//! replace, under the seat's own `<key>.lock`, never a rescan. [`read`] sums the rows inside the window for the board.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::mood::seat_key;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::fs::{read_no_follow, replace_unsynced, LockGuard, ReplaceOptions};
use serde_json::{json, Value};

/// Where the files live, under the state root (the hooks' global dir).
pub const DIR_KEY: &str = "seat_tools.dir";
pub const DIR_DEFAULT: &str = ".state/seat-tools";
pub const WINDOW_KEY: &str = "seat_tools.window_s";
pub const WINDOW_DEFAULT: f64 = 86_400.0;
/// One row's span: an hour, so a day is 24 rows and the window's edge is at most an hour coarse.
pub const BUCKET_KEY: &str = "seat_tools.bucket_s";
pub const BUCKET_DEFAULT: f64 = 3_600.0;
/// The most rows a file keeps whatever the settings say, and the bound one read holds the file to.
const ROWS_MAX: usize = 4_096;
const FILE_MAX: u64 = 256 << 10;
const LOCK_WAIT: Duration = Duration::from_secs(1);
const LOCK_STEP: Duration = Duration::from_millis(5);
const TOOLMIX_CACHE_CAP: usize = 256;

struct ToolmixCacheEntry {
    stamp: FileStamp,
    self_written: bool,
    bucket_s: f64,
    rows: Vec<Row>,
}

static TOOLMIX_CACHE: OnceLock<Mutex<Vec<(PathBuf, ToolmixCacheEntry)>>> = OnceLock::new();

fn toolmix_cache() -> &'static Mutex<Vec<(PathBuf, ToolmixCacheEntry)>> {
    TOOLMIX_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![toolmix_cache_census()]));
        Mutex::new(Vec::new())
    })
}

fn toolmix_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "seats.toolmix.cache",
        "toolmix.rs:TOOLMIX_CACHE",
        "TOOLMIX_CACHE_CAP (256) stat-keyed seat-tools cache",
    )
    .bound(TOOLMIX_CACHE_CAP);
    let Some(cache) = TOOLMIX_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, held| {
        let bytes: usize = held
            .capacity()
            .saturating_mul(std::mem::size_of::<(PathBuf, ToolmixCacheEntry)>())
            .saturating_add(
                held.iter()
                    .map(|(p, e)| p.as_os_str().len().saturating_add(e.rows.capacity() * std::mem::size_of::<Row>()))
                    .sum::<usize>(),
            );
        r.entries(held.len()).bytes(bytes as u64)
    })
}

fn toolmix_cache_evict(path: &Path) {
    if let Some(cache) = TOOLMIX_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn toolmix_cache_put(path: PathBuf, entry: ToolmixCacheEntry) {
    let mut held = toolmix_cache().lock().unwrap_or_else(|e| e.into_inner());
    fleetd_infra::filecache::hold_newest(&mut held, TOOLMIX_CACHE_CAP, (path, entry), |a, b| a.0 == b.0);
}

enum CachedLoad {
    Absent,
    Loaded(f64, Vec<Row>),
    Unread(String),
}

fn load_cached(path: &Path, default_bucket_s: f64) -> CachedLoad {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            toolmix_cache_evict(path);
            return CachedLoad::Absent;
        }
        Err(e) => {
            toolmix_cache_evict(path);
            return CachedLoad::Unread(format!("{} did not read: {e}", path.display()));
        }
    };
    if !meta.file_type().is_file() {
        toolmix_cache_evict(path);
        return CachedLoad::Unread(format!("{} did not read: not a regular file", path.display()));
    }
    let stamp = FileStamp::from_meta(&meta);
    {
        let mut held = toolmix_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == path) {
            if held[pos].1.stamp == stamp && (held[pos].1.self_written || stamp.settled()) {
                let bucket_s = held[pos].1.bucket_s;
                let rows = held[pos].1.rows.clone();
                fleetd_infra::filecache::touch(&mut held, pos);
                return CachedLoad::Loaded(bucket_s, rows);
            }
            held.remove(pos);
        }
    }
    let bytes = match read_no_follow(path, FILE_MAX, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            toolmix_cache_evict(path);
            return CachedLoad::Absent;
        }
        Err(e) => {
            toolmix_cache_evict(path);
            return CachedLoad::Unread(format!("{} did not read: {e}", path.display()));
        }
    };
    let doc = match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(doc) => doc,
        Err(e) => {
            toolmix_cache_evict(path);
            return CachedLoad::Unread(format!("{} is no JSON: {e}", path.display()));
        }
    };
    let bucket_s = doc["bucket_s"].as_f64().filter(|b| *b > 0.0).unwrap_or(default_bucket_s);
    let rows = rows_of(&doc);
    if FileStamp::of_file(path) == Some(stamp) {
        toolmix_cache_put(
            path.to_path_buf(),
            ToolmixCacheEntry { stamp, self_written: false, bucket_s, rows: rows.clone() },
        );
    } else {
        toolmix_cache_evict(path);
    }
    CachedLoad::Loaded(bucket_s, rows)
}

/// The three settings, each at its named default when unset or out of range.
#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub dir: String,
    pub window_s: f64,
    pub bucket_s: f64,
}

impl Knobs {
    pub fn new(dir: Option<&str>, window_s: Option<f64>, bucket_s: Option<f64>) -> Self {
        let dir = dir.map(str::trim).filter(|d| !d.is_empty() && !d.split('/').any(|p| p == "..")).unwrap_or(DIR_DEFAULT);
        let bucket_s = bucket_s.filter(|b| b.is_finite() && *b >= 60.0).unwrap_or(BUCKET_DEFAULT);
        let window_s = window_s.filter(|w| w.is_finite() && *w >= bucket_s).unwrap_or(WINDOW_DEFAULT.max(bucket_s));
        Self { dir: dir.to_owned(), window_s, bucket_s }
    }

    fn rows_kept(&self) -> usize {
        ((self.window_s / self.bucket_s).ceil() as usize + 1).min(ROWS_MAX)
    }
}

pub fn path(root: &Path, knobs: &Knobs, seat: &str) -> Option<PathBuf> {
    seat_key(seat).map(|key| root.join(&knobs.dir).join(format!("{key}.json")))
}

/// One row: its start and its counts — `tools`, `pa`, `grep`, and `auto` (fleet's own edit_check runs). The fifth
/// number is optional on read so pre-`auto` rows still parse.
type Row = [f64; 5];

fn rows_of(doc: &Value) -> Vec<Row> {
    doc["buckets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let r = r.as_array()?;
            let n = |i: usize| r.get(i).and_then(Value::as_f64).filter(|f| f.is_finite() && *f >= 0.0);
            // Columns 0-3 are the row; column 4 (`auto`) is absent on rows written before it existed.
            Some([n(0)?, n(1)?, n(2)?, n(3)?, n(4).unwrap_or(0.0)])
        })
        .collect()
}

/// Fold one answered call into the seat's rows: `tools` always, `pa` and `grep` when the call was one. Err names why
/// nothing was written (no seat token, the lock or the write failed); a lost count is safe, a doubled one is not, so the
/// caller writes it once its call's counters committed.
pub fn note(root: &Path, knobs: &Knobs, seat: &str, at: f64, pa: bool, grep: bool) -> Result<(), String> {
    bump(root, knobs, seat, at, [1.0, f64::from(u8::from(pa)), f64::from(u8::from(grep)), 0.0])
}

/// Fold one fleet-run edit_check execution into the seat's `auto` column: the check is fleet's own run of
/// `edit_check.command`, not a call the seat chose, so it never touches `tools`, `pa` or `grep`.
pub fn note_check(root: &Path, knobs: &Knobs, seat: &str, at: f64) -> Result<(), String> {
    bump(root, knobs, seat, at, [0.0, 0.0, 0.0, 1.0])
}

/// `delta`: the row's `[tools, pa, grep, auto]` increments.
fn bump(root: &Path, knobs: &Knobs, seat: &str, at: f64, delta: [f64; 4]) -> Result<(), String> {
    let key = seat_key(seat).ok_or_else(|| format!("seat_tools: {seat:?} is no seat token"))?;
    if !at.is_finite() {
        return Err("seat_tools: the call's time is no number".into());
    }
    let dir = root.join(&knobs.dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("seat_tools: {}: {e}", dir.display()))?;
    let _held = LockGuard::exclusive_until(&dir.join(format!("{key}.lock")), Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| format!("seat_tools: {key}.lock: {e}"))?;
    let path = dir.join(format!("{key}.json"));
    let mut rows = match load_cached(&path, knobs.bucket_s) {
        CachedLoad::Loaded(_, rows) => rows,
        CachedLoad::Absent | CachedLoad::Unread(_) => Vec::new(),
    };
    let start = (at / knobs.bucket_s).floor() * knobs.bucket_s;
    rows.retain(|r| r[0] + knobs.bucket_s > at - knobs.window_s);
    match rows.iter_mut().find(|r| r[0] == start) {
        Some(r) => {
            for i in 0..4 {
                r[i + 1] += delta[i];
            }
        }
        None => rows.push([start, delta[0], delta[1], delta[2], delta[3]]),
    }
    rows.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let over = rows.len().saturating_sub(knobs.rows_kept());
    rows.drain(..over);
    let int = |f: f64| f as i64;
    let doc = json!({"v": 1, "seat": seat, "bucket_s": int(knobs.bucket_s),
        "buckets": rows.iter().map(|r| json!([int(r[0]), int(r[1]), int(r[2]), int(r[3]), int(r[4])])).collect::<Vec<_>>()});
    let text = format!("{doc}\n");
    replace_unsynced(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("seat_tools: {}: {e:?}", path.display()))?;
    match FileStamp::of_file(&path) {
        Some(stamp) => {
            let bucket_s = int(knobs.bucket_s) as f64;
            let stored: Vec<Row> = rows
                .iter()
                .map(|r| [int(r[0]) as f64, int(r[1]) as f64, int(r[2]) as f64, int(r[3]) as f64, int(r[4]) as f64])
                .collect();
            toolmix_cache_put(path, ToolmixCacheEntry { stamp, self_written: true, bucket_s, rows: stored });
        }
        None => toolmix_cache_evict(&path),
    }
    Ok(())
}

/// The seat's counts over the window ending `now`: `{"state": "measured", "window_s", "tools", "pa", "grep"}`, or
/// `{"state": "none"|"unread", "window_s", "why"}` when no call of the seat has settled through the hooks (a harness the
/// hooks do not serve, or a seat idle past the window) or its file does not read. A row counts when any of its span is
/// inside the window, so the sum is at most one row's span wider than the window.
pub fn read(root: &Path, knobs: &Knobs, seat: &str, now: f64) -> Value {
    let window = knobs.window_s as i64;
    let Some(path) = path(root, knobs, seat) else {
        return json!({"state": "unread", "window_s": window, "why": format!("{seat:?} is no seat token")});
    };
    let (bucket, rows) = match load_cached(&path, knobs.bucket_s) {
        CachedLoad::Absent => {
            return json!({"state": "none", "window_s": window, "why": format!("no settled tool call recorded ({})", path.display())});
        }
        CachedLoad::Unread(why) => return json!({"state": "unread", "window_s": window, "why": why}),
        CachedLoad::Loaded(bucket, rows) => (bucket, rows),
    };
    let (mut tools, mut pa, mut grep, mut auto) = (0i64, 0i64, 0i64, 0i64);
    for r in rows.iter().filter(|r| r[0] + bucket > now - knobs.window_s && r[0] <= now) {
        tools += r[1] as i64;
        pa += r[2] as i64;
        grep += r[3] as i64;
        auto += r[4] as i64;
    }
    json!({"state": "measured", "window_s": window, "tools": tools, "pa": pa, "grep": grep, "auto": auto})
}

/// Every seat-tools file in the window, keyed by the seat it counts (`v` 1 rows only): the folder is the whole measure over `knobs.window_s`, while [`read`] answers one seat the board names.
pub fn window(root: &Path, knobs: &Knobs, now: f64) -> BTreeMap<String, Value> {
    let dir = root.join(&knobs.dir);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for entry in entries.flatten() {
        // A `<key>.json` counts, and nothing else: the same folder holds `<key>.lock`, which is no seat.
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(name) = name.strip_suffix(".json").map(str::to_owned) else {
            continue;
        };
        let file = dir.join(format!("{name}.json"));
        let got = match load_cached(&file, knobs.bucket_s) {
            CachedLoad::Absent => json!({"state": "none", "window_s": knobs.window_s as i64}),
            CachedLoad::Unread(why) => json!({"state": "unread", "window_s": knobs.window_s as i64, "why": why}),
            CachedLoad::Loaded(bucket, rows) => sum_rows(&rows, bucket, knobs, now),
        };
        // A file whose rows all fell out of the window is no seat over the window, exactly as a missing file is `none`.
        if got["state"] != "none" {
            out.insert(name.to_owned(), got);
        }
    }
    out
}

/// One file's in-window sum, as [`read`] reads it.
fn sum_rows(rows: &[Row], bucket: f64, knobs: &Knobs, now: f64) -> Value {
    let (mut tools, mut pa, mut grep, mut auto) = (0i64, 0i64, 0i64, 0i64);
    for r in rows.iter().filter(|r| r[0] + bucket > now - knobs.window_s && r[0] <= now) {
        tools += r[1] as i64;
        pa += r[2] as i64;
        grep += r[3] as i64;
        auto += r[4] as i64;
    }
    if tools == 0 && pa == 0 && grep == 0 && auto == 0 {
        json!({"state": "none", "window_s": knobs.window_s as i64})
    } else {
        json!({"state": "measured", "window_s": knobs.window_s as i64, "tools": tools, "pa": pa, "grep": grep, "auto": auto})
    }
}

/// The seat-tools folder's whole count over the window, split by the seats the board lists. The row's criterion
/// asks for the assistant's calls beside greps **for every working seat**, and the board reads the seats its roster
/// names, which is narrower than the folder. The fold is the count; the board's list only splits it, so the seats
/// off the list are named rather than missing. `assistant` is what [`words`] names as a counted call.
///
/// `off_board` holds the seats the folder counted that `on` does not name, each with its [`words`] clause. A seat `on`
/// names is already said by the board's own row (which [`read`] answers from the same file), so it appears here only
/// when it is missing from the folder altogether.
pub fn fold(root: &Path, knobs: &Knobs, on: &[String], assistant: &[String], now: f64) -> Value {
    let measured = window(root, knobs, now);
    let on_key: BTreeSet<String> = on.iter().map(|s| s.to_lowercase()).collect();
    let mut off_board: Vec<Value> = measured.iter().filter(|(k, _)| !on_key.contains(*k))
        .map(|(k, v)| json!({"seat": k, "words": words(knobs, v, assistant)})).collect();
    off_board.sort_by(|a, b| a["seat"].as_str().cmp(&b["seat"].as_str()));
    json!({"counted": measured.len(), "off_board": off_board})
}

/// The board's clause for one seat's reading: `tools 24h00m: pa N / grep M / tools T`, or what is unknown and why. The
/// window reads in the one keeper's words (fleetd_infra::time::age_hm), whole to the minute however it is set.
pub fn words(knobs: &Knobs, got: &Value, assistant: &[String]) -> String {
    let n = |k: &str| got[k].as_i64().unwrap_or(0);
    let window = fleetd_infra::time::age_hm(knobs.window_s);
    match got["state"].as_str() {
        Some("measured") => {
            let counts = format!("tools {window}: pa {} / grep {} / tools {}", n("pa"), n("grep"), n("tools"));
            if n("pa") != 0 {
                counts
            } else if n("tools") == 0 {
                format!("{counts} (pa 0: this seat settled no tool call in the window)")
            } else if assistant.is_empty() {
                format!("{counts} (pa 0: no assistant call is configured, so no settled call counts as one)")
            } else {
                format!("{counts} (pa 0: none of this seat's settled calls ran {})", assistant.join(" "))
            }
        }
        Some("none") => format!("tools {window}: none recorded"),
        _ => format!("tools {window}: UNKNOWN ({})", got["why"].as_str().unwrap_or("no reading")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_toolmix_note_and_read_avoid_disk_reread() {
        let dir = std::env::temp_dir().join(format!("g5-toolmix-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let knobs = Knobs::new(None, None, None);
        let base = 1_800_000_000.0;
        for h in 0..24 {
            note(&dir, &knobs, "seat-a", base - (23 - h) as f64 * 3600.0, h % 3 == 0, h % 2 == 0).unwrap();
        }
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 0..30 {
            note(&dir, &knobs, "seat-a", base + i as f64, i % 5 == 0, false).unwrap();
            assert_eq!(read(&dir, &knobs, "seat-a", base + i as f64)["state"], "measured");
            assert!(window(&dir, &knobs, base + i as f64).contains_key("seat-a"));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(warm_rchar < 4_096, "30 rapid toolmix note+read+window cycles read {warm_rchar} B (expected < 4 KiB)");
        assert_eq!(read(&dir, &knobs, "seat-a", base + 30.0)["tools"], 54);
        let target = path(&dir, &knobs, "seat-a").unwrap();
        let ext = json!({"v": 1, "seat": "seat-a", "bucket_s": 3600, "buckets": [[(base / 3600.0).floor() as i64 * 3600, 99, 1, 2, 0]]});
        replace_unsynced(&target, format!("{ext}\n").as_bytes(), ReplaceOptions { mode: 0o644 }).unwrap();
        assert_eq!(read(&dir, &knobs, "seat-a", base + 30.0)["tools"], 99);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
