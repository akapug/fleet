//! A seat's tool mix: a rolling count of its answered tool calls, its configured `pa` calls and its plain text-search reads
//! (`grep`, `egrep`, `fgrep`, `rg`, `git grep`, `sed -n`), so `fleet capacity board` shows how each seat uses the
//! prebugging tools (owner 12-12 21:45Z, relayed by meta: "optimal maximum use, and keep pushing the prebugging tools").
//! 12-12: a one-off scan of 24 h of transcripts (77 GB read) counted 440 pa calls of 144253 tool calls fleet-wide beside
//! 50994 plain greps; a board cannot read that way, so the hooks fold each call in as it settles.
//!
//! The file is `<root>/<seat_tools.dir>/<key>.json` (`key` the seat lowercased when it is a seat token, as the mood
//! files key it): `{"v": 1, "seat", "bucket_s", "buckets": [[start, tools, pa, grep], ...]}`, one row per
//! `seat_tools.bucket_s` that has a call, none older than `seat_tools.window_s`. [`note`] is the writer (fleetd-hooks
//! settle/record.rs, once the call's counters committed): one bounded read of at most window/bucket rows, one bump, one
//! replace, under the seat's own `<key>.lock`, never a rescan. [`read`] sums the rows inside the window for the board.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::mood::seat_key;
use fleetd_infra::fs::{read_no_follow, replace_unsynced, LockGuard, ReplaceOptions};
use serde_json::{json, Value};

/// Where the files live, under the state root (the hooks' global dir).
pub const DIR_KEY: &str = "seat_tools.dir";
pub const DIR_DEFAULT: &str = ".state/seat-tools";
/// The span the board sums: a day, the span the 12-12 transcript count read.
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

/// One row: its start and its three counts.
type Row = [f64; 4];

fn rows_of(doc: &Value) -> Vec<Row> {
    doc["buckets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let r = r.as_array()?;
            let n = |i: usize| r.get(i).and_then(Value::as_f64).filter(|f| f.is_finite() && *f >= 0.0);
            Some([n(0)?, n(1)?, n(2)?, n(3)?])
        })
        .collect()
}

/// Fold one answered call into the seat's rows: `tools` always, `pa` and `grep` when the call was one. Err names why
/// nothing was written (no seat token, the lock or the write failed); a lost count is safe, a doubled one is not, so the
/// caller writes it once its call's counters committed.
pub fn note(root: &Path, knobs: &Knobs, seat: &str, at: f64, pa: bool, grep: bool) -> Result<(), String> {
    let key = seat_key(seat).ok_or_else(|| format!("seat_tools: {seat:?} is no seat token"))?;
    if !at.is_finite() {
        return Err("seat_tools: the call's time is no number".into());
    }
    let dir = root.join(&knobs.dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("seat_tools: {}: {e}", dir.display()))?;
    let _held = LockGuard::exclusive_until(&dir.join(format!("{key}.lock")), Instant::now() + LOCK_WAIT, LOCK_STEP)
        .map_err(|e| format!("seat_tools: {key}.lock: {e}"))?;
    let path = dir.join(format!("{key}.json"));
    let mut rows = match read_no_follow(&path, FILE_MAX, false) {
        Ok((bytes, _)) => fleetd_infra::json::decode::<Value>(&bytes).map(|d| rows_of(&d)).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let start = (at / knobs.bucket_s).floor() * knobs.bucket_s;
    rows.retain(|r| r[0] + knobs.bucket_s > at - knobs.window_s);
    match rows.iter_mut().find(|r| r[0] == start) {
        Some(r) => {
            r[1] += 1.0;
            r[2] += f64::from(u8::from(pa));
            r[3] += f64::from(u8::from(grep));
        }
        None => rows.push([start, 1.0, f64::from(u8::from(pa)), f64::from(u8::from(grep))]),
    }
    rows.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let over = rows.len().saturating_sub(knobs.rows_kept());
    rows.drain(..over);
    let int = |f: f64| f as i64;
    let doc = json!({"v": 1, "seat": seat, "bucket_s": int(knobs.bucket_s),
        "buckets": rows.iter().map(|r| json!([int(r[0]), int(r[1]), int(r[2]), int(r[3])])).collect::<Vec<_>>()});
    let text = format!("{doc}\n");
    replace_unsynced(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| format!("seat_tools: {}: {e:?}", path.display()))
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
    let bytes = match read_no_follow(&path, FILE_MAX, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json!({"state": "none", "window_s": window, "why": format!("no settled tool call recorded ({})", path.display())});
        }
        Err(e) => return json!({"state": "unread", "window_s": window, "why": format!("{} did not read: {e}", path.display())}),
    };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else {
        return json!({"state": "unread", "window_s": window, "why": format!("{} is no JSON", path.display())});
    };
    let bucket = doc["bucket_s"].as_f64().filter(|b| *b > 0.0).unwrap_or(knobs.bucket_s);
    let (mut tools, mut pa, mut grep) = (0i64, 0i64, 0i64);
    for r in rows_of(&doc).iter().filter(|r| r[0] + bucket > now - knobs.window_s && r[0] <= now) {
        tools += r[1] as i64;
        pa += r[2] as i64;
        grep += r[3] as i64;
    }
    json!({"state": "measured", "window_s": window, "tools": tools, "pa": pa, "grep": grep})
}

/// The board's clause for one seat's reading: `tools 24h00m: pa N / grep M / tools T`, or what is unknown and why. The
/// window reads in the one keeper's words (fleetd_infra::time::age_hm), whole to the minute however it is set.
pub fn words(knobs: &Knobs, got: &Value) -> String {
    let n = |k: &str| got[k].as_i64().unwrap_or(0);
    let window = fleetd_infra::time::age_hm(knobs.window_s);
    match got["state"].as_str() {
        Some("measured") => format!("tools {window}: pa {} / grep {} / tools {}", n("pa"), n("grep"), n("tools")),
        Some("none") => format!("tools {window}: none recorded"),
        _ => format!("tools {window}: UNKNOWN ({})", got["why"].as_str().unwrap_or("no reading")),
    }
}
