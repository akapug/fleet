//! READY COST: how long a ready tip has waited from its first `fleet land --apply` ask (or in-flight marker or station
//! ticket, earliest) until main takes it (gen3 fleetd/readycost.py; owner 12-04, meld-1796430089; commits 388d70ed8feb,
//! b7c6604f42fb, e222e0319175, 203650204752).
//!
//! Pure over records already read: never writes, refuses, gates, pages or waits.

use super::super::git;
use super::{over, project_root, repo_state_dir, train_root, LEDGER};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub const SHOW: &str = "land.ready_cost.show";
pub const EXTRA: &str = "land.ready_cost.extra_queues";
pub const STALE: &str = "land.ready_cost.stale_h";
pub const HOUR: f64 = 3600.0;
pub const DAY: f64 = 86400.0;
const DEFAULT_TAIL_BYTES: usize = 4 * 1024 * 1024;
const LANDED: [&str; 4] = ["landed", "already-on-main", "carried", "already"];
/// A refusal of the tip's own content, not of the queue: `refused:tests` is what the lander writes where the rung said no
/// on content (gen3 land/lander.py `on_content`). The tip waits on its cure, not on the land queue, so the lane's clock
/// stops and its next ask starts a fresh one (gen3 5d57c367dd43, fleetd/readycost.py OWN_RED).
const OWN_RED: [&str; 1] = ["refused:tests"];

#[derive(Clone, Debug, PartialEq)]
pub struct ReadyTip {
    pub lane: String,
    pub tip: Option<String>,
    pub since: f64,
    pub age_s: f64,
    pub seat: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlyingTip {
    pub lane: String,
    pub age_s: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TicketTip {
    pub lane: String,
    pub tip: Option<String>,
    pub ts: f64,
    pub actor: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExtraTip {
    pub name: String,
    pub tip: Option<String>,
    pub since: f64,
    pub seat: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReadyCost {
    pub tips: Vec<ReadyTip>,
    pub count: usize,
    pub oldest: Option<ReadyTip>,
    pub lands_1h: Option<usize>,
    pub lands_24h: Option<usize>,
    pub why: Option<String>,
}

impl ReadyCost {
    pub fn to_value(&self) -> Value {
        let tip_val = |t: &ReadyTip| {
            json!({
                "lane": t.lane,
                "tip": t.tip,
                "since": t.since,
                "age_s": t.age_s,
                "seat": t.seat,
            })
        };
        json!({
            "tips": self.tips.iter().map(tip_val).collect::<Vec<_>>(),
            "count": self.count,
            "oldest": self.oldest.as_ref().map(tip_val),
            "lands_1h": self.lands_1h,
            "lands_24h": self.lands_24h,
            "why": self.why,
        })
    }
}

/// `47m`, `3h12m`, `2d4h`: a wait in the fewest characters that still read at a glance.
pub fn age(seconds: f64) -> String {
    let m = (seconds.max(0.0) / 60.0).floor() as u64;
    if m < 60 {
        format!("{m}m")
    } else if m < 48 * 60 {
        format!("{}h{:02}m", m / 60, m % 60)
    } else {
        format!("{}d{}h", m / 1440, (m % 1440) / 60)
    }
}

fn finite_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

#[derive(Clone)]
struct LaneWait {
    lane: String,
    since: f64,
    last: f64,
    tip: Option<String>,
    seat: Option<String>,
}

/// Pure calculation over records already read (gen3 fleetd/readycost.py `ready_cost`).
/// `on_main` is called only for candidate tips that survived staleness filtering, so 0 ready tips spend 0 git.
#[allow(clippy::too_many_arguments)]
pub fn ready_cost(
    runs: Option<&[Value]>,
    now: f64,
    flying: &[FlyingTip],
    tickets: &[TicketTip],
    extra: &[ExtraTip],
    stale_s: f64,
    truncated: bool,
    mut on_main: Option<&mut dyn FnMut(&str) -> bool>,
) -> ReadyCost {
    let mut lanes: BTreeMap<String, LaneWait> = BTreeMap::new();
    let mut first_ts: Option<f64> = None;
    let mut landed_at: Vec<f64> = Vec::new();

    if let Some(rows) = runs {
        for r in rows {
            let Some(ts) = finite_num(r.get("ts")) else { continue };
            first_ts = Some(first_ts.map_or(ts, |f| f.min(ts)));
            let lane = non_empty_str(r.get("lane"));
            let outcome = r.get("outcome").and_then(Value::as_str).unwrap_or("");
            let is_train = lane.as_deref().is_some_and(|l| l.starts_with("train/"));
            if outcome == "landed" && !is_train {
                let at = finite_num(r.get("pushed_ts"))
                    .or_else(|| Some(ts + finite_num(r.get("wall_s")).unwrap_or(0.0)));
                if let Some(at) = at {
                    landed_at.push(at);
                }
            }
            let Some(lane) = lane else { continue };
            if is_train || r.get("apply").and_then(Value::as_bool) != Some(true) || outcome == "dry-run" {
                continue;
            }
            if LANDED.contains(&outcome) {
                lanes.remove(&lane);
                continue;
            }
            // Clocking a tip's own red would put the largest READY number on the tips that most need curing, and a seat
            // reading "READY 3h" on its own red learns that waiting is the cost rather than the red.
            if OWN_RED.contains(&outcome) {
                lanes.remove(&lane);
                continue;
            }
            let tip = non_empty_str(r.get("tip")).or_else(|| non_empty_str(r.get("head")));
            let seat = non_empty_str(r.get("actor"));
            let entry = lanes.entry(lane.clone()).or_insert(LaneWait {
                lane,
                since: ts,
                last: ts,
                tip: None,
                seat: None,
            });
            // A retry never resets `since`: keep the earliest ask.
            entry.since = entry.since.min(ts);
            entry.last = entry.last.max(ts);
            if tip.is_some() {
                entry.tip = tip;
            }
            if seat.is_some() {
                entry.seat = seat;
            }
        }
    }

    for row in flying {
        if row.lane.is_empty() || !row.age_s.is_finite() {
            continue;
        }
        let started = now - row.age_s;
        let entry = lanes.entry(row.lane.clone()).or_insert(LaneWait {
            lane: row.lane.clone(),
            since: started,
            last: now,
            tip: None,
            seat: None,
        });
        entry.since = entry.since.min(started);
        entry.last = now;
    }

    for t in tickets {
        if t.lane.is_empty() || !t.ts.is_finite() {
            continue;
        }
        let entry = lanes.entry(t.lane.clone()).or_insert(LaneWait {
            lane: t.lane.clone(),
            since: t.ts,
            last: t.ts,
            tip: None,
            seat: None,
        });
        entry.since = entry.since.min(t.ts);
        entry.last = entry.last.max(t.ts);
        if t.tip.is_some() {
            entry.tip = t.tip.clone();
        }
        if t.actor.is_some() {
            entry.seat = t.actor.clone();
        }
    }

    let mut tips: Vec<ReadyTip> = Vec::new();
    for entry in lanes.into_values() {
        if now - entry.last > stale_s {
            continue;
        }
        if let (Some(tip), Some(check)) = (entry.tip.as_deref(), on_main.as_deref_mut()) {
            if check(tip) {
                continue;
            }
        }
        tips.push(ReadyTip {
            lane: entry.lane,
            tip: entry.tip,
            since: entry.since,
            age_s: (now - entry.since).max(0.0),
            seat: entry.seat,
        });
    }

    for ex in extra {
        if ex.name.is_empty() || !ex.since.is_finite() {
            continue;
        }
        tips.push(ReadyTip {
            lane: ex.name.clone(),
            tip: ex.tip.clone(),
            since: ex.since,
            age_s: (now - ex.since).max(0.0),
            seat: ex.seat.clone(),
        });
    }

    tips.sort_by(|a, b| a.since.total_cmp(&b.since).then_with(|| a.lane.cmp(&b.lane)));

    let count_span = |span: f64| -> Option<usize> {
        if runs.is_none() || (truncated && first_ts.is_none_or(|f| f > now - span)) {
            return None;
        }
        Some(landed_at.iter().filter(|&&at| now - span <= at && at <= now).count())
    };
    let oldest = tips.first().cloned();
    let count = tips.len();
    ReadyCost {
        tips,
        count,
        oldest,
        lands_1h: count_span(HOUR),
        lands_24h: count_span(DAY),
        why: runs.is_none().then(|| "the land runs record did not read".into()),
    }
}

fn fmt_count(v: Option<usize>) -> String {
    v.map_or_else(|| "?".into(), |n| n.to_string())
}

/// The land meter's headline clause: `lands 24h N, last hour M; K ready, oldest 3h12m (lane tip, seat)`.
pub fn headline(cost: &ReadyCost) -> String {
    let base = format!(
        "lands 24h {}, last hour {}",
        fmt_count(cost.lands_24h),
        fmt_count(cost.lands_1h)
    );
    let Some(oldest) = &cost.oldest else {
        let suffix = cost.why.as_deref().map(|w| format!(" (UNKNOWN: {w})")).unwrap_or_default();
        return format!("{base}; nothing ready waits{suffix}");
    };
    let tip_part = oldest
        .tip
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|t| format!(" {}", super::super::git::short(t)))
        .unwrap_or_default();
    let seat = oldest.seat.as_deref().filter(|s| !s.is_empty()).unwrap_or("seat UNKNOWN");
    format!(
        "{base}; {} ready, oldest {} ({}{tip_part}, {seat})",
        cost.count,
        age(oldest.age_s),
        oldest.lane
    )
}

/// The clause for one lane's own queued/refused line: `READY 47m, 3 ahead; main took 2 land(s) in the last hour`.
pub fn tip_clause(cost: &ReadyCost, lane: &str) -> Option<String> {
    if lane.is_empty() {
        return None;
    }
    let mine = cost.tips.iter().find(|t| t.lane == lane)?;
    let ahead = cost.tips.iter().filter(|t| t.since < mine.since).count();
    Some(format!(
        "READY {}, {ahead} ahead; main took {} land(s) in the last hour",
        age(mine.age_s),
        fmt_count(cost.lands_1h)
    ))
}

/// One read-only `git for-each-ref` for `<clone path>:<ref prefix>` (gen3 `readycost.extra_refs`).
/// A spec without `:prefix` reads nothing and runs no git.
pub fn extra_refs<F>(mut git_call: F, spec: &str) -> Vec<ExtraTip>
where
    F: FnMut(&str, &[&str]) -> Result<String, String>,
{
    let Some((path, prefix)) = spec.split_once(':') else { return Vec::new() };
    if path.is_empty() || prefix.is_empty() {
        return Vec::new();
    }
    let Ok(out) = git_call(
        path,
        &["for-each-ref", "--format=%(refname)%09%(objectname)%09%(committerdate:unix)", prefix],
    ) else {
        return Vec::new();
    };
    let base = Path::new(path.trim_end_matches('/'))
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path);
    let mut refs = Vec::new();
    for line in out.lines() {
        let mut parts = line.split('\t');
        let (Some(refname), Some(oid), Some(ts_s)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let Ok(since) = ts_s.trim().parse::<f64>() else { continue };
        if !since.is_finite() {
            continue;
        }
        let short_name = refname.strip_prefix(prefix).unwrap_or(refname).trim_start_matches('/');
        let short_name = if short_name.is_empty() { refname } else { short_name };
        refs.push(ExtraTip {
            name: format!("{base}:{short_name}"),
            tip: (!oid.is_empty()).then(|| oid.to_owned()),
            since,
            seat: None,
        });
    }
    refs
}

/// Read `(show, stale_s, extra_queues)` from fab/fleet global settings overrides.
pub(crate) fn read_config(fleet_home: &Path, fab_home: &Path, at: f64) -> (bool, f64, Vec<String>) {
    let empty = std::sync::Arc::new(Map::new());
    let fleet_doc = super::cached_override_doc(fleet_home).unwrap_or_else(|_| std::sync::Arc::clone(&empty));
    let fab_doc = super::cached_override_doc(fab_home).unwrap_or(empty);
    let pick = |key: &str| over(&fleet_doc, key, at).or_else(|| over(&fab_doc, key, at));
    let show = pick(SHOW).and_then(Value::as_bool).unwrap_or(true);
    let stale_h = pick(STALE).and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(24.0);
    let extra = pick(EXTRA)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    (show, stale_h * HOUR, extra)
}

/// The `land` rows of a land record's last `budget` bytes, followed by offset: kept per record with the bytes each
/// came from, a call reads only what was appended since the last and drops rows from the front past `budget`; a record
/// replaced, cut short, or grown by more than `budget` at once is read afresh from its tail (12-12 22:46Z: the meter's
/// pass read the whole record to keep its last 4 MiB, 84 MB a pass on the hub).
struct TailRows {
    id: (u64, u64),
    cursor: u64,
    rows: std::collections::VecDeque<(usize, Option<Value>)>,
    bytes: usize,
    truncated: bool,
}

static TAILS: std::sync::Mutex<BTreeMap<std::path::PathBuf, TailRows>> = std::sync::Mutex::new(BTreeMap::new());
/// Records followed at once; past it the oldest-named is dropped and read afresh when next asked.
const TAILS_MAX: usize = 64;

/// Read bounded tail rows from `land_runs.jsonl` (returns `(Option<rows>, truncated)`): a final link, a directory or an
/// unreadable record is None, an absent one no rows.
pub(crate) fn read_tail_rows(path: &Path, budget: usize) -> (Option<Vec<Value>>, bool) {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let mut tails = TAILS.lock().unwrap_or_else(|p| p.into_inner());
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tails.remove(path);
            return (Some(Vec::new()), false);
        }
        _ => {
            tails.remove(path);
            return (None, false);
        }
    };
    // fail-open-allow: a record that does not open (a link swapped in, a FIFO) reads None, UNKNOWN to the meter, never no rows.
    let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) else { return (None, false) };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return (None, false);
    }
    let Ok(opened) = file.metadata() else { return (None, false) };
    let (id, size) = ((opened.dev(), opened.ino()), opened.size());
    if (meta.dev(), meta.ino()) != id {
        return (None, false);
    }
    let kept = tails.remove(path).filter(|t| t.id == id && t.cursor <= size && size - t.cursor <= budget as u64);
    let fresh = kept.is_none();
    let mut t = kept.unwrap_or(TailRows { id, cursor: size.saturating_sub(budget as u64), rows: Default::default(), bytes: 0, truncated: false });
    if fresh {
        t.truncated = t.cursor > 0;
    }
    let mut buf = Vec::new();
    if file.seek(SeekFrom::Start(t.cursor)).is_err() || file.take(size - t.cursor).read_to_end(&mut buf).is_err() {
        return (None, false);
    }
    let mut from = 0;
    if fresh && t.cursor > 0 {
        // The tail starts mid-line: its first line is the one before it, cut.
        from = buf.iter().position(|b| *b == b'\n').map_or(buf.len(), |at| at + 1);
    }
    let whole = buf.iter().rposition(|b| *b == b'\n').map_or(from, |at| (at + 1).max(from));
    for line in buf[from..whole].split_inclusive(|b| *b == b'\n') {
        let row = serde_json::from_slice::<Value>(line).ok().filter(|v| v.get("kind").and_then(Value::as_str) == Some("land"));
        t.rows.push_back((line.len(), row));
        t.bytes += line.len();
    }
    while t.bytes > budget {
        let Some((len, _)) = t.rows.pop_front() else {
            t.bytes = 0;
            break;
        };
        t.bytes = t.bytes.saturating_sub(len);
        t.truncated = true;
    }
    t.cursor += whole as u64;
    let mut rows: Vec<Value> = t.rows.iter().filter_map(|(_, v)| v.clone()).collect();
    let truncated = t.truncated;
    while tails.len() >= TAILS_MAX {
        let Some(first) = tails.keys().next().cloned() else { break };
        tails.remove(&first);
    }
    tails.insert(path.to_path_buf(), t);
    rows.sort_by(|a, b| {
        finite_num(a.get("ts"))
            .unwrap_or(0.0)
            .total_cmp(&finite_num(b.get("ts")).unwrap_or(0.0))
    });
    (Some(rows), truncated)
}

/// Format `serves.blocks` (`N@T`: count of waiting ready tips and mean start epoch to 3 decimals) for fabd's
/// `dispatch.blocked_wait_rank`, or None when nothing waits.
pub fn serves_blocks(tips: &[ReadyTip]) -> Option<String> {
    if tips.is_empty() {
        return None;
    }
    let sum: f64 = tips.iter().map(|t| t.since).sum();
    let mean = sum / (tips.len() as f64);
    Some(format!("{}@{mean:.3}", tips.len()))
}

/// Read `ReadyCost` for `where_`'s project from its real run record (gen3 `fleetd/readycost.py::read`).
pub fn read(
    where_: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    now: f64,
    tickets: &[TicketTip],
) -> ReadyCost {
    let (_, stale_s, _) = read_config(fleet_home, fab_home, now);
    let root = project_root(where_);
    let path = repo_state_dir(fab_home, &train_root(&root, fleet_home))
        .join(".state")
        .join("landfast")
        .join(LEDGER);
    let (rows, truncated) = read_tail_rows(&path, DEFAULT_TAIL_BYTES);
    let trunk_ref = rows
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .rev()
        .filter_map(|r| r.get("trunk_ref").and_then(Value::as_str))
        .find(|s| s.starts_with("refs/heads/"))
        .map(|s| s.replacen("refs/heads/", "refs/remotes/origin/", 1))
        .unwrap_or_else(|| "refs/remotes/origin/main".into());
    // Lazy trunk resolution: spends 0 git if no tip is asked (gen3 e222e0319175).
    let mut trunk_head: Option<Option<String>> = None;
    let mut on_main = |tip: &str| -> bool {
        let head = trunk_head.get_or_insert_with(|| {
            let ran = git::run(where_, &["rev-parse", "--verify", "-q", &trunk_ref], Duration::from_secs(10), &[]);
            let sha = git::py_strip(&ran.out);
            (ran.ok() && !sha.is_empty()).then(|| sha.to_owned())
        });
        let Some(head) = head.as_deref() else { return false };
        git::run(where_, &["merge-base", "--is-ancestor", tip, head], Duration::from_secs(10), &[]).ok()
    };
    ready_cost(rows.as_deref(), now, &[], tickets, &[], stale_s, truncated, Some(&mut on_main))
}

/// The queued/refused suffix (`; READY ...`) for `lane` from its project's real run record, or `""` when off or not waiting.
pub fn queue_suffix(
    where_: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    lane: &str,
    now: f64,
    tickets: &[TicketTip],
) -> String {
    let (show, _, _) = read_config(fleet_home, fab_home, now);
    if !show {
        return String::new();
    }
    let cost = read(where_, fleet_home, fab_home, now, tickets);
    tip_clause(&cost, lane).map(|c| format!("; {c}")).unwrap_or_default()
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn summary_line_non_ascii_tip_does_not_panic() {
        let tip = ReadyTip {
            lane: "lane/x".into(),
            tip: Some("aaaaaaaaaaaé".into()),
            since: 100.0,
            age_s: 60.0,
            seat: Some("seat-a".into()),
        };
        let cost = ReadyCost {
            tips: vec![tip.clone()],
            count: 1,
            oldest: Some(tip),
            lands_1h: Some(1),
            lands_24h: Some(1),
            why: None,
        };
        let line = headline(&cost);
        assert!(line.contains("lane/x"));
    }
}
