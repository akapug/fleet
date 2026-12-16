//! The lane-capacity sample: one row a minute into `<global>/.state/lane-capacity.jsonl`, the ledger the console's
//! Utilization page draws.
//!
//! Ported from Gen3 `fleetd/lanecap.py` (`sample` :139, `record` :226, `_trim` :262, the ring lock :243). Gen5 mounted the
//! alert's judges (`lane_passes::{at_width, idle_families, lanecap_offer_text}`) but never the writer, so the ledger's
//! newest row aged out and `/utilization` (a stable page) drew "no samples in this window" five days after the last gen3
//! sample. This module is the writer alone: it reads the resident's free-slots memos, the capacity modes and the seat
//! verdicts, and appends one compact row under the ring's own lock, trimming when the ring passes its bound.
//!
//! What a row says (gen3's own doc, :141-157): `seats` is one `[seat, project, family, running, available, source]` per
//! seat, where RUNNING is the seat's own turn (1 while it reads Working) plus its memo's subagents and AVAILABLE is its own
//! lane plus the subagent lanes it may run (`effective`). A memo older than `stopguard.slots_memo_s` is UNKNOWN, never
//! zero; one older than `bones.lanecap.gone_after_s` is a seat that has gone and is left out. `unknown` names the seats
//! the row could not count, `families` the modes' `[mode, lanes]` per base family, and `pace` (only when measured) the
//! largest per-minute share among a family's seats.

use fleetd_infra::fs::{open_no_follow, LockGuard};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// The ledger's name under the state dir (gen3 `lanecap.py:34`).
pub const LEDGER: &str = "lane-capacity.jsonl";

/// One seat as a row counts it: the memo's fields, its age judged by the caller's `now`.
#[derive(Clone, Debug, PartialEq)]
pub struct SampleSeat {
    pub seat: String,
    /// The register's project, else the memo's own word, else `"-"`.
    pub project: String,
    /// The family the seat is charted under (the mode label when modes are joined).
    pub family: String,
    /// The subagent count from the memo, None when the memo does not count them.
    pub subs: Option<i64>,
    /// The subagent lanes the seat may run (the memo's `effective`), None when it does not say.
    pub effective: Option<i64>,
    /// The memo's write time (epoch seconds).
    pub at: f64,
}

/// Inputs of one sample: what the caller read this minute.
pub struct SampleInput<'a> {
    pub now: f64,
    pub seats: &'a [SampleSeat],
    /// The seat verdict at the sample ("Working", "Cut off", or None when it did not read): the turn bit.
    pub verdict: &'a dyn Fn(&str) -> Option<String>,
    /// The capacity modes' rows in their own order, `(key, mode, lanes)`: a row keyed `base@project` is homed and only
    /// adds its lanes to `base`; a row keyed `base` sets `base`'s label and adds to whatever is held.
    pub families: &'a [(String, String, Option<i64>)],
    /// `{seat: share}` from the per-minute plan controller; empty when nothing was measured.
    pub pace: &'a BTreeMap<String, f64>,
    /// `stopguard.slots_memo_s`: a memo older than this is UNKNOWN.
    pub memo_s: f64,
    /// `bones.lanecap.gone_after_s`: a memo older than this is a gone seat, left out.
    pub gone_after_s: Option<f64>,
}

/// gen3's `WORKING` verdict word (`fleetd/seats/state.py`).
pub const WORKING: &str = "Working";

/// One sample row (gen3 `lanecap.sample`): `{at, seats, unknown, families}` plus `pace` only when measured.
pub fn sample(input: &SampleInput<'_>) -> Value {
    let mut seats: Vec<Value> = Vec::new();
    let mut unknown: Vec<Value> = Vec::new();
    let mut paced: BTreeMap<String, f64> = BTreeMap::new();
    for m in input.seats {
        if input.gone_after_s.is_some_and(|g| input.now - m.at > g) {
            continue;
        }
        if let Some(share) = input.pace.get(&m.seat).copied().filter(|s| *s >= 0.0) {
            let e = paced.entry(m.family.clone()).or_insert(0.0);
            if share > *e {
                *e = round3(share);
            }
        }
        let fresh = m.at.is_finite() && (0.0..=input.memo_s).contains(&(input.now - m.at));
        let (Some(subs), Some(effective)) = (m.subs, m.effective) else {
            unknown.push(json!([m.seat, m.project, m.family]));
            continue;
        };
        if !fresh {
            unknown.push(json!([m.seat, m.project, m.family]));
            continue;
        }
        let state = (input.verdict)(&m.seat);
        let turn = i64::from(state.as_deref() == Some(WORKING));
        // gen3: "turn %s + %d subagent%s", the turn digit "1"/"0"/"?" (?" when the verdict did not read).
        let turn_word = if turn == 1 { "1" } else if state.is_some() { "0" } else { "?" };
        let source = format!("turn {turn_word} + {subs} subagent{}", if subs == 1 { "" } else { "s" });
        seats.push(json!([m.seat, m.project, m.family, turn + subs, 1 + effective.max(subs), source]));
    }
    let mut families: Vec<(String, Value)> = Vec::new();
    for (key, mode, lanes) in input.families {
        let base = key.split('@').next().unwrap_or(key);
        let homed = key.contains('@');
        let idx = families.iter().position(|(b, _)| b == base);
        match (idx, homed) {
            // gen3 :219-222: a shared row sets the label and adds to what is held; a homed row only adds its lanes.
            (None, _) | (Some(_), false) => {
                let had = idx.and_then(|i| families[i].1.as_array().and_then(|a| a.get(1)).and_then(Value::as_i64));
                let total = match (had, *lanes) {
                    (None, l) => json!(l),
                    (Some(h), Some(l)) => json!(h + l),
                    (Some(h), None) => json!(h),
                };
                let entry = json!([mode, total]);
                match idx {
                    Some(i) => families[i].1 = entry,
                    None => families.push((base.to_string(), entry)),
                }
            }
            (Some(i), true) => {
                if let Some(add) = *lanes {
                    let arr = families[i].1.as_array_mut().expect("two-field entry");
                    let had = arr[1].as_i64().unwrap_or(0);
                    arr[1] = json!(had + add);
                }
            }
        }
    }
    let families: Map<String, Value> = families.into_iter().collect();
    let mut out = Map::new();
    out.insert("at".into(), json!(round1(input.now)));
    out.insert("seats".into(), Value::Array(seats));
    out.insert("unknown".into(), Value::Array(unknown));
    out.insert("families".into(), Value::Object(families));
    if !paced.is_empty() {
        out.insert("pace".into(), serde_json::to_value(paced).unwrap_or(Value::Null));
    }
    Value::Object(out)
}

fn round1(x: f64) -> f64 { (x * 10.0).round() / 10.0 }
fn round3(x: f64) -> f64 { (x * 1000.0).round() / 1000.0 }

/// Append `row`, then trim the ring past `max_bytes` to half of it (gen3 `lanecap.record`: one writer, the bones clock,
/// so a plain append under this ring's own lock; never the chained ledger append a trim's replaced file would break).
/// Returns whether the row was written.
pub fn record(state_dir: &Path, row: &Value, max_bytes: u64) -> bool {
    let path = state_dir.join(LEDGER);
    let mut line = serde_json::to_string(row).unwrap_or_default();
    line.push('\n');
    let lock_path = state_dir.join(format!("{LEDGER}.lock"));
    let Ok(_guard) = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(5), Duration::from_millis(20)) else {
        return false;
    };
    let wrote = (|| -> std::io::Result<()> {
        let mut f = open_no_follow(&path, std::fs::OpenOptions::new().create(true).append(true), false)?;
        f.write_all(line.as_bytes())?;
        drop(f);
        if std::fs::metadata(&path)?.len() > max_bytes {
            trim(&path, max_bytes / 2)?;
        }
        Ok(())
    })();
    wrote.is_ok()
}

/// Rewrite the ledger keeping its newest whole lines within `keep_bytes` (a new file renamed over the old, so a reader's
/// fold sees the new inode and reads its bound from the end).
fn trim(path: &Path, keep_bytes: u64) -> std::io::Result<()> {
    let data = fleetd_infra::fs::read_regular(path)?;
    let keep = keep_bytes.min(data.len() as u64) as usize;
    let mut tail = &data[data.len() - keep..];
    if keep < data.len() && !tail.is_empty() {
        tail = match tail.iter().position(|b| *b == b'\n') {
            Some(cut) => &tail[cut + 1..],
            None => &[],
        };
    }
    fleetd_infra::fs::replace_atomic(path, tail, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| std::io::Error::other(e.to_string()))
}
