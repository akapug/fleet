//! The record is the launcher's own status log (`<batch root>/status-log.jsonl`, one JSON row a minute, written by the
//! drain's sync script beside `status.json`): `{batch_id, at, cards_expected, done, green, running, queued, ready,
//! paused, where}`. Its `ready`/`queued` are DERIVED (`cards_expected - done - running`), so a starved pool looks the
//! same in them as an empty one: the independent count is the drain's per-card rows (`<batch root>/<sub>/drain.jsonl`),
//! each with the epoch second it started; a card with no row yet, or a row whose start is after the sample, had not
//! launched at that instant.
//!
//! A sample is starved-suspect when the independent count is above zero and the record's `running` is zero. A window
//! is the span one sample opens, `WINDOW_S` wide: it is starved only when it holds a sample of that batch at both ends,
//! no gap between neighbours runs past the cadence bound, and every sample in it is starved-suspect. One clean sample
//! inside the window clears it, so a pool that drains and refills is not mistaken for a standing one.

use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::json;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

/// The window a standing starvation must last, and the task row's 15 minutes.
pub const WINDOW_S: f64 = 900.0;
/// The gap bound between two samples of one window: the producer's 60 s cadence plus a minute of slack for a
/// skipped write or a clock step. A longer gap leaves the window unproven, never starved.
pub const MAX_GAP_S: f64 = 120.0;

/// One status-log row, read.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub batch_id: String,
    /// The row's `at`, epoch seconds.
    pub at: f64,
    pub running: i64,
    pub queued: i64,
    pub ready: i64,
    /// The row's `cards_expected`, the batch's plan: with it, a card with no drain row yet counts as not launched.
    pub cards_expected: Option<i64>,
}

/// One sample joined to its independent count.
#[derive(Clone, Debug, PartialEq)]
pub struct Joined {
    pub sample: Sample,
    /// Cards of the batch that had not launched at the sample's instant, counted from the drain rows alone.
    pub not_launched: usize,
}

/// The verdict for one window: which sample opened it, the numbers inside it, and whether it was starved.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub batch_id: String,
    pub from: f64,
    pub to: f64,
    pub samples: usize,
    /// The largest gap between two neighbours in the window.
    pub max_gap_s: f64,
    /// The independent count's lowest and highest inside the window.
    pub min_not_launched: usize,
    pub max_not_launched: usize,
    /// The record's lowest and highest running inside the window.
    pub min_running: i64,
    pub max_running: i64,
    /// Every sample starved-suspect (not launched above zero, running zero) and the cadence unbroken.
    pub starved: bool,
}

/// The status log's rows, in file order; a line that does not hold a batch row is named and skipped.
pub fn read_log(text: &str) -> Result<Vec<Sample>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = json::decode(line.as_bytes()).map_err(|e| format!("status-log line {}: {e}", n + 1))?;
        let Some(batch_id) = row["batch_id"].as_str() else { continue };
        let Some(at) = row["at"].as_str().and_then(fleetd_infra::time::parse_ts_epoch) else {
            return Err(format!("status-log line {}: no readable `at`", n + 1));
        };
        let count = |field: &str| row[field].as_i64().unwrap_or(0);
        out.push(Sample {
            batch_id: batch_id.to_owned(),
            at,
            running: count("running"),
            queued: count("queued"),
            ready: count("ready"),
            cards_expected: row["cards_expected"].as_i64(),
        });
    }
    Ok(out)
}

/// The epoch second a started card began, per drain row; a row with no numeric `start` is named and skipped.
pub fn read_drain(text: &str) -> Result<Vec<f64>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = json::decode(line.as_bytes()).map_err(|e| format!("drain line {}: {e}", n + 1))?;
        match row["start"].as_f64() {
            Some(start) => out.push(start),
            None => eprintln!("standby: drain line {} has no `start`; it is not counted", n + 1),
        }
    }
    Ok(out)
}

/// `starts` sorted once, for [`join`] over many samples.
pub fn sorted(starts: &[f64]) -> Vec<f64> {
    let mut v = starts.to_vec();
    v.sort_by(f64::total_cmp);
    v
}

/// One sample joined to the independent count: the plan (`cards_expected`) less the cards whose drain row starts
/// before the sample's instant. The drain writes a card's row when the card ends, so a card that has not launched yet
/// has no row at all: counting only rows that start after the sample would read a live starved pool (or one whose
/// cards never launch) as nothing planned. With no `cards_expected` on the row, the rows starting at or after the
/// sample are the count.
pub fn join(sample: Sample, sorted_starts: &[f64]) -> Joined {
    let launched = sorted_starts.partition_point(|s| *s < sample.at);
    let by_rows = sorted_starts.len() - launched;
    let not_launched = match sample.cards_expected {
        Some(expected) => usize::try_from(expected).unwrap_or(0).saturating_sub(launched).max(by_rows),
        None => by_rows,
    };
    Joined { sample, not_launched }
}

/// Every window of `batch`, oldest first, at the task's own span and cadence bound ([`WINDOW_S`], [`MAX_GAP_S`]).
pub fn windows(rows: &[Joined], batch: &str) -> Vec<Window> {
    windows_of(rows, batch, WINDOW_S, MAX_GAP_S)
}

/// Every window of `batch` at span `window_s` and gap bound `max_gap_s`, oldest first. A sample opens a window; the
/// window is every sample inside `window_s` of it, judged only when a sample lands in `[end, end + max_gap_s]` (a
/// cadence drifts a second or two, so that sample is what proves the window ran to its end; else it is the record's
/// end, not a standing pool), every sample of it is starved-suspect, and no two neighbours sit further apart than
/// `max_gap_s` (else the pool may have drained and refilled unseen between them).
pub fn windows_of(rows: &[Joined], batch: &str, window_s: f64, max_gap_s: f64) -> Vec<Window> {
    let of: Vec<&Joined> = rows.iter().filter(|j| j.sample.batch_id == batch).collect();
    let mut out = Vec::new();
    for (i, open) in of.iter().enumerate() {
        let end = open.sample.at + window_s;
        let up_to = |at: f64| -> Vec<&Joined> { of[i..].iter().copied().take_while(|j| j.sample.at <= at).collect() };
        // The record proves the window ran to its end when a sample lands in [end, end + max_gap_s].
        let covering = up_to(end + max_gap_s);
        let Some(cover) = covering.last() else { continue };
        if cover.sample.at < end {
            continue;
        }
        let inside = up_to(end);
        let Some(last) = inside.last() else { continue };
        let tail_gap = covering
            .iter()
            .find(|j| j.sample.at >= end)
            .map_or(0.0, |first_cover| (first_cover.sample.at - last.sample.at).max(0.0));
        let gap = inside
            .windows(2)
            .map(|p| p[1].sample.at - p[0].sample.at)
            .fold(0.0, f64::max)
            .max(tail_gap);
        // One sample with nothing running is a hiccup, not a standing pool: every sample must be starved-suspect.
        let all_starved = inside.iter().all(|j| j.not_launched > 0 && j.sample.running == 0);
        out.push(Window {
            batch_id: batch.to_owned(),
            from: open.sample.at,
            to: last.sample.at,
            samples: inside.len(),
            max_gap_s: gap,
            min_not_launched: inside.iter().map(|j| j.not_launched).min().unwrap_or(0),
            max_not_launched: inside.iter().map(|j| j.not_launched).max().unwrap_or(0),
            min_running: inside.iter().map(|j| j.sample.running).min().unwrap_or(0),
            max_running: inside.iter().map(|j| j.sample.running).max().unwrap_or(0),
            starved: all_starved && gap <= max_gap_s,
        });    }
    out
}

/// The one line a verdict prints: the window, its numbers and the verdict word.
pub fn line(w: &Window, stamp: impl Fn(f64) -> String) -> String {
    format!(
        "standby {} {}..{}: {} samples, max gap {}s, not launched {}-{}, running {}-{}: {}",
        w.batch_id,
        stamp(w.from),
        stamp(w.to),
        w.samples,
        w.max_gap_s as i64,
        w.min_not_launched,
        w.max_not_launched,
        w.min_running,
        w.max_running,
        if w.starved { "STARVED (planned input standing 15 min, nothing running)" } else { "not starved" },
    )
}

/// The instant a row prints: `YYYY-MM-DDTHH:MM:SSZ`, as the log writes it.
pub fn stamp(t: f64) -> String {
    let secs = t.floor();
    fleetd_infra::time::UtcTimestamp::from_unix_parts(secs as i64, ((t - secs) * 1e9) as u32)
        .map(|s| s.format_utc_seconds())
        .unwrap_or_else(|| format!("@{t:.0}"))
}

const USAGE: &str = "standby [--json] [BATCH ROOT]...";

/// `fleet capacity standby [--json] [BATCH ROOT]...`: for each batch root, the first window of its status log, joined
/// to its drain rows, and whether the pool stood starved. A root is a directory holding `status-log.jsonl` and each
/// `<sub>/drain.jsonl` (the launcher's own record layout); with no root the command is a usage refusal, since no
/// batch root is a setting this duty could name for the caller.
pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    let json_out = rest.iter().any(|a| a == "--json");
    let roots: Vec<&str> = rest.iter().filter(|a| *a != "--json").map(String::as_str).collect();
    if roots.iter().any(|r| r.starts_with('-')) {
        return CliAnswer::refuse(2, format!("fleet capacity standby: unknown arg ({USAGE})"));
    }
    if roots.is_empty() {
        return CliAnswer::refuse(2, format!("fleet capacity standby: name at least one batch root ({USAGE})"));
    }
    let mut lines = Vec::new();
    let mut docs = Vec::new();
    for root in roots {
        let root = Path::new(root);
        match judge(root) {
            Err(why) => {
                lines.push(format!("standby {}: UNKNOWN ({why})", root.display()));
                docs.push(json!({"root": root.display().to_string(), "state": "UNKNOWN", "why": why}));
            }
            Ok(windows) => {
                if windows.is_empty() {
                    lines.push(format!("standby {}: no batch's window is closed in its record yet", root.display()));
                }
                for w in windows {
                    lines.push(line(&w, stamp));
                    docs.push(json!({"root": root.display().to_string(), "state": "OK", "batch_id": w.batch_id,
                        "from": stamp(w.from), "to": stamp(w.to), "samples": w.samples, "max_gap_s": w.max_gap_s,
                        "min_not_launched": w.min_not_launched, "max_not_launched": w.max_not_launched,
                        "min_running": w.min_running, "max_running": w.max_running, "starved": w.starved}));
                }
            }
        }
    }
    let _ = call;
    if json_out {
        return CliAnswer::out(0, vec![String::from_utf8_lossy(&json::encode(&Value::Array(docs)).unwrap_or_default()).into()]);
    }
    CliAnswer::out(0, lines)
}

/// A record file read whole, its error carried out with its path.
fn read_text(path: &Path) -> Result<String, String> {
    let bytes = fleetd_infra::filecache::read_bounded(path, 16 << 20).map_err(|e| format!("{}: {e}", path.display()))?;
    String::from_utf8(bytes.to_vec()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Every batch's windows a root's record holds, joined to the drain rows under it.
pub fn judge(root: &Path) -> Result<Vec<Window>, String> {
    let log = root.join("status-log.jsonl");
    let text = read_text(&log)?;
    let rows = read_log(&text)?;
    let mut starts = Vec::new();
    let entries = std::fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let mut dirs = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", root.display()))?.path();
        if path.join("drain.jsonl").is_file() {
            dirs.push(path);
        }
    }
    dirs.sort();
    for dir in dirs {
        let drain = dir.join("drain.jsonl");
        let text = read_text(&drain)?;
        starts.extend(read_drain(&text)?);
    }
    let starts = sorted(&starts);
    let joined: Vec<Joined> = rows.into_iter().map(|s| join(s, &starts)).collect();
    let names: BTreeSet<String> = joined.iter().map(|j| j.sample.batch_id.clone()).collect();
    Ok(names.into_iter().flat_map(|b| windows(&joined, &b)).collect())
}
