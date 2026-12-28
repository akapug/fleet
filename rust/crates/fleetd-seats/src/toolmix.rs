//! The file is `<root>/.state/seat-tools/<key>.json` (`key` the seat lowercased when it is a seat token, as the mood
//! files key it): `{"v": 1, "seat", "bucket_s", "buckets": [[start, tools, pa, grep, auto], ...]}`, one row per
//! `BUCKET_DEFAULT` (1h) that has a call, none older than `seat_tools.window_s`. `auto` counts fleet's OWN
//! edit_check runs (edit_check.command executions, `note_check`) — never the seat's choice, so they sit in their
//! own column apart from `pa`. Rows written before the column existed carry four numbers and still read (auto 0);
//! readers that know only four ignore the fifth, so both directions stay compatible at `v` 1. [`note`] is the writer (fleetd-hooks
//! settle/record.rs, once the call's counters committed): one bounded read of at most window/bucket rows, one bump, one
//! replace, under the seat's own `<key>.lock`, never a rescan. [`read`] sums the rows inside the window for the board.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::mood::seat_key;
use fleetd_infra::fs::{read_no_follow, replace_unsynced, LockGuard, ReplaceOptions};
use serde_json::{json, Value};

/// Where the files live, under the state root (the hooks' global dir).
pub const DIR_DEFAULT: &str = ".state/seat-tools";
pub const WINDOW_DEFAULT: f64 = 86_400.0;
/// One row's span: an hour, so a day is 24 rows and the window's edge is at most an hour coarse.
pub const BUCKET_DEFAULT: f64 = 3_600.0;
/// The most rows a file keeps whatever the settings say, and the bound one read holds the file to.
const ROWS_MAX: usize = 4_096;
const FILE_MAX: u64 = 256 << 10;
const LOCK_WAIT: Duration = Duration::from_secs(1);
const LOCK_STEP: Duration = Duration::from_millis(5);
enum Load {
    Absent,
    Loaded(f64, Vec<Row>),
    Unread(String),
}

/// One bounded read of the seat's file.
fn load(path: &Path, default_bucket_s: f64) -> Load {
    match std::fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_file() => return Load::Unread(format!("{} did not read: not a regular file", path.display())),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Load::Absent,
        Err(e) => return Load::Unread(format!("{} did not read: {e}", path.display())),
    }
    let bytes = match read_no_follow(path, FILE_MAX, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Load::Absent,
        Err(e) => return Load::Unread(format!("{} did not read: {e}", path.display())),
    };
    let doc = match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(doc) => doc,
        Err(e) => return Load::Unread(format!("{} is no JSON: {e}", path.display())),
    };
    let bucket_s = doc["bucket_s"].as_f64().filter(|b| *b > 0.0).unwrap_or(default_bucket_s);
    Load::Loaded(bucket_s, rows_of(&doc))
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
    let mut rows = match load(&path, knobs.bucket_s) {
        Load::Loaded(_, rows) => rows,
        Load::Absent | Load::Unread(_) => Vec::new(),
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
    let (bucket, rows) = match load(&path, knobs.bucket_s) {
        Load::Absent => {
            return json!({"state": "none", "window_s": window, "why": format!("no settled tool call recorded ({})", path.display())});
        }
        Load::Unread(why) => return json!({"state": "unread", "window_s": window, "why": why}),
        Load::Loaded(bucket, rows) => (bucket, rows),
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
        let got = match load(&file, knobs.bucket_s) {
            Load::Absent => json!({"state": "none", "window_s": knobs.window_s as i64}),
            Load::Unread(why) => json!({"state": "unread", "window_s": knobs.window_s as i64, "why": why}),
            Load::Loaded(bucket, rows) => sum_rows(&rows, bucket, knobs, now),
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
