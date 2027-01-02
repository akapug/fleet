//! The front's handler deadlines, read from the calls the front recorder already wrote: the hub layer's `handler deadlines` row.
//!
//! THE SOURCE, which already exists: the front recorder (fleetd-front recorder.rs) writes one line per answered call to
//! `<fleet global>/.state/frontrecord/<YYYYMMDDTHH>.jsonl` with its op, its time and the sha256 of the answer's bytes. A
//! handler_deadline answer is always the same bytes, so its digest names it without any value being recorded. Each look
//! reads only the bytes appended since the last (a cursor per hour file; the first look reads at most READ_MAX bytes
//! back), and keeps the calls of the last `stack.hub.deadline_window_s`.
//!
//!   judge   per op over the window: BROKEN when its deadlines are at least `stack.hub.deadline_min_count` AND more than
//!   `stack.hub.deadline_share_pct` of its calls, naming each such op with its counts. Calls answered within
//!   `stack.hub.accept_start_grace_s` of the front process's start (the pid serve-phase.json names) are kept
//!   out: a start's own slow answers are its start window. No recorded call in the window reads unmeasured (the
//!   recorder may be off: `fleetd.front_record_*`), never ok.
//!   limits  an op the recorder redacts whole carries no digest, so its deadlines are not counted; a multiplexed verb is
//!   counted under its op; a call the recorder dropped is not seen.

use super::look::LookSettings;
use super::{LayerState, StackItem};
use std::collections::BTreeMap;
use std::path::Path;

pub const NAME: &str = "handler deadlines";
pub const ATTEMPT_AGE_NAME: &str = "running attempts";
/// The most bytes one look reads of the recorder's files (a first look on a full hour, or a look after a long gap).
const READ_MAX: u64 = 8 << 20;
/// Aggregation granularity for retained deadline counts: one bucket per half minute (30 s) per op,
/// keeping memory O(ops * window / 30s) instead of O(calls) under sustained hook traffic.
const BUCKET_S: i64 = 30;

fn bucket_of(at: f64) -> i64 {
    (at.floor() as i64).div_euclid(BUCKET_S)
}

/// Oldest currently running write attempt sampled from the front's attempts table.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningAttemptSample {
    pub age_s: f64,
    pub running: usize,
    pub op: String,
    pub verb: Option<String>,
}

/// Live reader for the front's oldest running write attempt.
#[derive(Clone)]
pub struct AttemptRead(std::sync::Arc<dyn Fn() -> Option<RunningAttemptSample> + Send + Sync>);

impl AttemptRead {
    pub fn new(f: impl Fn() -> Option<RunningAttemptSample> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(f))
    }

    pub fn read(&self) -> Option<RunningAttemptSample> {
        (self.0)()
    }
}

impl std::fmt::Debug for AttemptRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttemptRead(..)")
    }
}

pub fn deadline_sha() -> String {
    use std::sync::OnceLock;
    static SHA: OnceLock<String> = OnceLock::new();
    SHA.get_or_init(|| {
        let answer = serde_json::json!({"ok": false, "error": "handler_deadline"});
        let body = serde_json::to_vec(&answer).expect("a serde_json Value always encodes");
        fleetd_infra::crypto::sha256_hex(&body)
    })
    .clone()
}

type CallBuckets = BTreeMap<i64, BTreeMap<String, (u64, u64)>>;
type VerbBuckets = BTreeMap<i64, BTreeMap<(String, String), u64>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeadlineState {
    pub seen: bool,
    /// Per half-minute bucket counts `{bucket -> {op -> (calls, deadlines)}}`; None: the folder did not read this look.
    buckets: Option<CallBuckets>,
    /// Monotonic revision bumped whenever `buckets` or `verb_buckets` change (avoids cloning state on each look).
    pub(super) revision: u64,
    /// {hour file name: [inode, offset]} the next look resumes each file at.
    pub cursor: BTreeMap<String, (u64, u64)>,
    /// (pid, start epoch) of the process serve-phase.json names, for the start window.
    pub start: Option<(u32, f64)>,
    /// Late calls carrying a routed CLI verb, aggregated per half-minute bucket: `{bucket -> {(op, verb) -> count}}`.
    verb_buckets: VerbBuckets,
    /// True once a live running-attempts reader has been sampled on this hub.
    pub attempt_bound: bool,
    /// Oldest currently running write attempt sampled on the last look, or None when 0 attempts are running.
    pub oldest_attempt: Option<RunningAttemptSample>,
}

#[cfg(test)]
impl DeadlineState {
    /// Number of per-window `(bucket, op)` entries held in memory for deadline judging.
    fn retained_entries(&self) -> usize {
        self.buckets.as_ref().map_or(0, |bs| bs.values().map(BTreeMap::len).sum())
    }

    /// Approximate heap bytes retained by the bucketed window state (excluding cursor).
    fn approx_heap_bytes(&self) -> usize {
        let calls_b = self.buckets.as_ref().map_or(0, |bs| {
            bs.values()
                .map(|ops| {
                    ops.len() * (std::mem::size_of::<(String, (u64, u64))>() + 16)
                        + ops.keys().map(String::capacity).sum::<usize>()
                })
                .sum::<usize>()
        });
        let verbs_b = self
            .verb_buckets
            .values()
            .map(|vs| {
                vs.len() * (std::mem::size_of::<((String, String), u64)>() + 16)
                    + vs.keys().map(|(o, v)| o.capacity() + v.capacity()).sum::<usize>()
            })
            .sum::<usize>();
        calls_b + verbs_b
    }
}

fn is_hour(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 17
        && b[8] == b'T'
        && name.ends_with(".jsonl")
        && b[..8].iter().chain(&b[9..11]).all(u8::is_ascii_digit)
}

pub(super) fn hour_of(epoch: f64) -> String {
    let days = (epoch / 86400.0).floor() as i64;
    let secs = epoch - days as f64 * 86400.0;
    let (y, m, d) = fleetd_infra::time::civil_from_days(days);
    let hh = (secs / 3600.0) as u64;
    format!("{y:04}{m:02}{d:02}T{hh:02}")
}

#[derive(serde::Deserialize)]
struct RecordLine<'a> {
    #[serde(default)]
    at: Option<f64>,
    #[serde(default, borrow)]
    op: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow)]
    answer_sha256: Option<std::borrow::Cow<'a, str>>,
    #[serde(default)]
    joined: Option<bool>,
    #[serde(default, borrow)]
    verb: Option<std::borrow::Cow<'a, str>>,
}

fn scan_journal(
    folder: &Path,
    cursor: &BTreeMap<String, (u64, u64)>,
    now: f64,
    window_s: f64,
    read_max: u64,
    mut on_call: impl FnMut(f64, &str, bool, Option<&str>),
) -> Option<BTreeMap<String, (u64, u64)>> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".jsonl") && is_hour(n))
        .collect();
    names.sort();
    let since = now - window_s;
    let first = hour_of(since);
    let deadline_sha = deadline_sha();
    let mut kept: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut budget = read_max;
    for name in names {
        if &name[..name.len() - 6] < first.as_str() {
            continue;
        }
        let path = folder.join(&name);
        let Ok(mut fh) = std::fs::File::open(&path) else { continue };
        let Ok(meta) = fh.metadata() else { continue };
        use std::io::{Read as _, Seek as _, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        let ino = meta.ino();
        let size = meta.len();
        let (cur_ino, offset) = cursor.get(&name).copied().unwrap_or((u64::MAX, u64::MAX));
        let fresh = cur_ino != ino || offset > size;
        let mut offset = if fresh {
            size.saturating_sub(budget)
        } else {
            offset
        };
        let want = size.saturating_sub(offset).min(budget);
        if want == 0 {
            if !fresh || budget > 0 {
                kept.insert(name, (ino, offset));
            }
            continue;
        }
        if fh.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut buf = Vec::with_capacity(usize::try_from(want).unwrap_or(0).min(256 * 1024));
        if fh.take(want).read_to_end(&mut buf).is_err() {
            continue;
        }
        let data: &[u8] = &buf;
        budget = budget.saturating_sub(data.len() as u64);
        let end = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let mut lines: Vec<&[u8]> = data[..end].split(|&b| b == b'\n').collect();
        if lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if fresh && offset > 0 {
            lines.remove(0); // a first read from the middle starts inside a line
        }
        offset += end as u64;
        kept.insert(name, (ino, offset));
        for line in lines {
            if !line.windows(4).any(|w| w == b"\"op\"") {
                continue;
            }
            let Ok(doc) = serde_json::from_slice::<RecordLine<'_>>(line) else { continue };
            let (Some(at), Some(op)) = (doc.at, doc.op.as_deref()) else { continue };
            if (since..=now).contains(&at) {
                let late = doc.answer_sha256.as_deref() == Some(deadline_sha.as_str());
                if doc.joined == Some(true) && late {
                    continue;
                }
                let verb = if late {
                    doc.verb.as_deref().filter(|v| !v.is_empty())
                } else {
                    None
                };
                on_call(at, op, late, verb);
            }
        }
    }
    Some(kept)
}

pub fn derive(
    state: &mut DeadlineState,
    at: f64,
    look: &LookSettings,
    folder: Option<&Path>,
    proc: &Path,
    phase_pid: Option<u32>,
) {
    let Some(folder) = folder else { return };
    state.seen = true;
    let window = look.deadline_window_s;
    let min_bucket = bucket_of(at - window);
    let mut added_buckets: CallBuckets = BTreeMap::new();
    let mut added_verbs: VerbBuckets = BTreeMap::new();
    let mut saw_new = false;
    let Some(cursor) = scan_journal(folder, &state.cursor, at, window, READ_MAX, |when, op, late, verb| {
        saw_new = true;
        let b = bucket_of(when);
        let ops = added_buckets.entry(b).or_default();
        if let Some(counts) = ops.get_mut(op) {
            counts.0 += 1;
            if late {
                counts.1 += 1;
            }
        } else {
            ops.insert(op.to_owned(), (1, u64::from(late)));
        }
        if let Some(v) = verb {
            let vb = added_verbs.entry(b).or_default();
            *vb.entry((op.to_owned(), v.to_owned())).or_insert(0) += 1;
        }
    }) else {
        if state.buckets.take().is_some() || !state.verb_buckets.is_empty() {
            state.verb_buckets.clear();
            state.revision = state.revision.wrapping_add(1);
        }
        return;
    };
    let mut changed = state.buckets.is_none() || saw_new;
    let buckets = state.buckets.get_or_insert_with(BTreeMap::new);
    let before_b = buckets.len();
    buckets.retain(|&b, _| b >= min_bucket);
    if buckets.len() != before_b {
        changed = true;
    }
    for (b, ops) in added_buckets {
        if b < min_bucket {
            continue;
        }
        let target = buckets.entry(b).or_default();
        for (op, (n, d)) in ops {
            let entry = target.entry(op).or_insert((0, 0));
            entry.0 += n;
            entry.1 += d;
        }
    }
    let before_v = state.verb_buckets.len();
    state.verb_buckets.retain(|&b, _| b >= min_bucket);
    if state.verb_buckets.len() != before_v {
        changed = true;
    }
    for (b, verbs) in added_verbs {
        if b < min_bucket {
            continue;
        }
        let target = state.verb_buckets.entry(b).or_default();
        for (k, c) in verbs {
            *target.entry(k).or_insert(0) += c;
        }
    }
    if changed {
        state.revision = state.revision.wrapping_add(1);
    }
    state.cursor = cursor;
    if let Some(pid) = phase_pid {
        if state.start.is_none_or(|(p, _)| p != pid) {
            // The process's start epoch: /proc/<pid>/stat start ticks and /proc/uptime, the same read acceptq's owner does.
            state.start = acceptq_start(proc, pid, at);
        }
    }
}

fn acceptq_start(proc: &Path, pid: u32, at: f64) -> Option<(u32, f64)> {
    let raw = super::look::text(&proc.join(pid.to_string()).join("stat"))?;
    let ticks: f64 = raw.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()?;
    let up: f64 = super::look::text(&proc.join("uptime"))?.split_whitespace().next()?.parse().ok()?;
    Some((pid, at - (up - ticks / 100.0).max(0.0)))
}

/// Record the latest sampled oldest running write attempt for the `running attempts` hub row.
pub fn derive_attempts(state: &mut DeadlineState, sample: Option<RunningAttemptSample>) {
    state.attempt_bound = true;
    state.oldest_attempt = sample;
}

/// The `running attempts` item: Ok when 0 attempts are running or the oldest is below `max_s` (1800 s),
/// Broken at or over `max_s` so a hung body cannot go quiet after its initial deadline.
pub fn attempt_age_item(sample: Option<&RunningAttemptSample>, max_s: f64) -> StackItem {
    let bar = format!(
        "oldest running attempt < {}",
        fleetd_infra::time::ago_words(max_s)
    );
    let Some(s) = sample.filter(|s| s.running > 0) else {
        return StackItem::new(ATTEMPT_AGE_NAME, LayerState::Ok, "0 running attempts", bar);
    };
    let age_s = s.age_s.max(0.0);
    let what = match s.verb.as_deref().filter(|v| !v.is_empty()) {
        Some(v) => format!("{} [{v}]", s.op),
        None => s.op.clone(),
    };
    let state = if age_s >= max_s { LayerState::Broken } else { LayerState::Ok };
    StackItem::new(
        ATTEMPT_AGE_NAME,
        state,
        format!(
            "{} running; oldest {what} running {} ({age_s:.1}s)",
            s.running,
            fleetd_infra::time::ago_words(age_s)
        ),
        bar,
    )
}

pub fn items(state: &DeadlineState, look: &LookSettings, at: f64) -> Vec<StackItem> {
    let mut out = Vec::new();
    if state.seen {
        out.push(deadline_item(state, look, at));
    }
    if state.attempt_bound {
        out.push(attempt_age_item(state.oldest_attempt.as_ref(), look.attempt_age_max_s));
    }
    out
}

fn deadline_item(state: &DeadlineState, look: &LookSettings, at: f64) -> StackItem {
    let window = look.deadline_window_s;
    let bar = format!(
        "per op: < {} deadlines or <= {}% of its calls over {}",
        look.deadline_min_count as u64,
        look.deadline_share_pct,
        fleetd_infra::time::ago_words(window)
    );
    let Some(buckets) = &state.buckets else {
        return StackItem::new(
            NAME,
            LayerState::Unmeasured,
            "no front recorder folder".to_owned(),
            bar,
        );
    };
    let grace = look.accept_start_grace_s;
    let floor = state.start.map_or(0.0, |(_, s)| s + grace);
    let min_bucket = bucket_of(at - window);
    let past_floor = |b: i64| state.start.is_none() || (b * BUCKET_S) as f64 >= floor;
    let mut n: BTreeMap<&str, u64> = BTreeMap::new();
    let mut d: BTreeMap<&str, u64> = BTreeMap::new();
    for (&b, ops) in buckets {
        if b < min_bucket || !past_floor(b) {
            continue;
        }
        for (op, &(calls, late)) in ops {
            *n.entry(op.as_str()).or_insert(0) += calls;
            if late > 0 {
                *d.entry(op.as_str()).or_insert(0) += late;
            }
        }
    }
    let total: u64 = n.values().sum();
    if total == 0 {
        return StackItem::new(
            NAME,
            LayerState::Unmeasured,
            format!(
                "no recorded call in the last {}{}",
                fleetd_infra::time::ago_words(window),
                if state.start.is_some() { " past the front's start window" } else { "" }
            ),
            bar,
        );
    }
    let mut worst: Vec<(u64, &str)> = d.iter().map(|(op, &c)| (c, *op)).collect();
    worst.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(a.1)));
    let over: Vec<(u64, &str)> = worst
        .iter()
        .copied()
        .filter(|(c, op)| *c >= look.deadline_min_count as u64 && 100.0 * *c as f64 > look.deadline_share_pct * n[op] as f64)
        .collect();
    let breached = !over.is_empty();
    let shown: Vec<(u64, &str)> = if breached { over } else { worst };
    let mut verb_counts: BTreeMap<&str, BTreeMap<&str, u64>> = BTreeMap::new();
    for (&b, verbs) in &state.verb_buckets {
        if b < min_bucket || !past_floor(b) {
            continue;
        }
        for ((op, verb), &count) in verbs {
            *verb_counts.entry(op.as_str()).or_default().entry(verb.as_str()).or_insert(0) += count;
        }
    }
    let words = shown
        .iter()
        .take(6)
        .map(|(c, op)| {
            let base = format!("{op} {c} of {} ({:.0}%)", n[op], 100.0 * *c as f64 / n[op] as f64);
            let Some(by_verb) = verb_counts.get(op) else { return base };
            if by_verb.is_empty() {
                return base;
            }
            let mut parts: Vec<(&str, u64)> = by_verb.iter().map(|(&v, &vc)| (v, vc)).collect();
            parts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            let detail = parts.into_iter().take(4).map(|(v, vc)| format!("{v}: {vc}")).collect::<Vec<_>>().join(", ");
            format!("{base} [{detail}]")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let deadlines_total: u64 = d.values().sum();
    if breached {
        return StackItem::new(
            NAME,
            LayerState::Broken,
            format!("answered handler_deadline over {}: {words}", fleetd_infra::time::ago_words(window)),
            bar,
        );
    }
    StackItem::new(
        NAME,
        LayerState::Ok,
        format!(
            "{deadlines_total} deadline(s) in {total} calls over {}{}",
            fleetd_infra::time::ago_words(window),
            if words.is_empty() { String::new() } else { format!(": {words}") }
        ),
        bar,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// The read the teeth reach: `scan_journal` with its calls collected (the crate's public door is `derive`).
    fn read(
        folder: &Path,
        cursor: &BTreeMap<String, (u64, u64)>,
        now: f64,
        window_s: f64,
        read_max: u64,
    ) -> Option<(Vec<(f64, String, bool)>, BTreeMap<String, (u64, u64)>)> {
        let mut rows = Vec::new();
        let kept = scan_journal(folder, cursor, now, window_s, read_max, |at, op, late, _verb| {
            rows.push((at, op.to_owned(), late));
        })?;
        Some((rows, kept))
    }

    #[test]
    fn a_first_look_inside_a_file_skips_the_partial_line() {
        let dir = std::env::temp_dir().join(format!(
            "g5-partial-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_796_523_045.0;
        let file = dir.join(format!("{}.jsonl", hour_of(now)));
        let sha = deadline_sha();
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&file).unwrap());
            writeln!(w, "{}", serde_json::json!({"header": {"v": 1, "started": now, "first_seq": 1}})).unwrap();
            for i in 0..300usize {
                writeln!(
                    w,
                    "{}",
                    serde_json::json!({
                        "seq": i + 1,
                        "at": now - 590.0 + 590.0 * i as f64 / 299.0,
                        "op": "cli.run",
                        "fields": {},
                        "write": false,
                        "answer_bytes": 39,
                        "answer_sha256": if i < 10 { sha.clone() } else { "other".to_string() },
                    })
                )
                .unwrap();
            }
            w.flush().unwrap();
        }
        let (rows, _cursor) = read(&dir, &BTreeMap::new(), now, 600.0, 5000).unwrap();
        assert!(!rows.is_empty() && rows.len() < 300, "{}", rows.len());
        assert!(rows.iter().all(|(_, op, _)| op.as_str() == "cli.run"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .unwrap()
    }

    /// Phase 6 tooth: the journal read must seek to the file cursor and read only newly appended
    /// bytes, never calling `std::fs::read` on the entire multi-MB frontrecord hour file every 30s.
    #[test]
    fn incremental_read_seeks_cursor_instead_of_rereading_full_hour_file() {
        let dir = std::env::temp_dir().join(format!(
            "g5-p6-deadlines-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_797_226_800.0;
        let hour = hour_of(now);
        let file = dir.join(format!("{hour}.jsonl"));
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&file).unwrap());
            let pad = "x".repeat(450);
            for i in 0..10_000usize {
                let row = serde_json::json!({
                    "at": now - 600.0 + (i as f64) * 0.01,
                    "op": "hook",
                    "answer_sha256": "ok",
                    "pad": pad,
                    "i": i,
                });
                writeln!(w, "{row}").unwrap();
            }
            w.flush().unwrap();
        }
        let file_bytes = std::fs::metadata(&file).unwrap().len();
        assert!(file_bytes > 4 * 1024 * 1024, "fixture must be > 4 MiB, got {file_bytes}");

        // Cold read establishes cursor at EOF.
        let (rows0, mut cursor) = read(&dir, &BTreeMap::new(), now, 1800.0, READ_MAX).unwrap();
        assert_eq!(rows0.len(), 10_000);

        let dl_sha = deadline_sha();
        #[cfg(target_os = "linux")]
        let r0 = thread_rchar();

        let mut seen_late = 0usize;
        for step in 1..=10usize {
            {
                let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
                let row = serde_json::json!({
                    "at": now + step as f64,
                    "op": "cli.run",
                    "verb": "seat",
                    "unit": "a.service",
                    "shape": {"flags": ["--json"], "kinds": ["word"]},
                    "hook": {"event": "Stop"},
                    "answer_sha256": dl_sha,
                });
                writeln!(f, "{row}").unwrap();
            }
            let (rows, next) = read(&dir, &cursor, now + step as f64 + 1.0, 1800.0, READ_MAX).unwrap();
            assert_eq!(rows.len(), 1, "step {step} must read only the 1 newly appended row");
            assert!(rows[0].2, "step {step} must detect handler_deadline sha");
            seen_late += 1;
            cursor = next;
        }
        assert_eq!(seen_late, 10);

        #[cfg(target_os = "linux")]
        {
            let delta = thread_rchar().saturating_sub(r0);
            eprintln!("AB_DEADLINES_STACK_HUB: file_bytes={file_bytes} 10_incremental_reads={delta} B (baseline ~{} B)", file_bytes * 10);
            assert!(
                delta < 256 * 1024,
                "10 incremental deadline reads over {file_bytes} B hour file read {delta} B (expected < 256 KiB)"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_budget_exhausted_fresh_file_is_retried_next_tick_not_pinned_at_eof() {
        let dir = std::env::temp_dir().join(format!(
            "g5-13707-deadlines-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_797_226_800.0;
        let read_max: u64 = 4096;
        // Two hour keys inside one 7200 s window: the older file is bigger than read_max.
        let h_old = hour_of(now - 7000.0);
        let h_new = hour_of(now - 60.0);
        assert_ne!(h_old, h_new, "fixture needs two distinct hour keys");
        let old = dir.join(format!("{h_old}.jsonl"));
        let new = dir.join(format!("{h_new}.jsonl"));
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&old).unwrap());
            let pad = "x".repeat(380);
            for i in 0..20usize {
                writeln!(
                    w,
                    "{}",
                    serde_json::json!({"at": now - 7000.0 + i as f64, "op": "hook", "answer_sha256": "ok", "pad": pad})
                )
                .unwrap();
            }
        }
        assert!(
            std::fs::metadata(&old).unwrap().len() > read_max,
            "the older file must exceed read_max so the budget exhausts on it"
        );
        {
            let mut w = std::fs::File::create(&new).unwrap();
            for i in 0..2usize {
                writeln!(
                    w,
                    "{}",
                    serde_json::json!({"at": now - 60.0 + i as f64, "op": "budget-retry", "answer_sha256": "ok"})
                )
                .unwrap();
            }
        }
        // Tick 1: read_max < total hour-file bytes; the older file exhausts the budget.
        let (rows0, cursor) = read(&dir, &BTreeMap::new(), now, 7200.0, read_max).unwrap();
        let counted0 = rows0.iter().filter(|(_, op, _)| op == "budget-retry").count();
        assert_eq!(
            counted0, 0,
            "tick 1: the budget exhausted on the older file, so the newest file reads nothing yet"
        );
        // Tick 2: budget restored. The newest file must be read, not pinned at EOF.
        let (rows1, _cursor1) = read(&dir, &cursor, now + 1.0, 7200.0, read_max).unwrap();
        let counted1 = rows1.iter().filter(|(_, op, _)| op == "budget-retry").count();
        assert_eq!(
            counted1, 2,
            "tick 2 with the budget restored must read the newest file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derive_aggregates_12000_calls_into_half_minute_buckets_preserving_verdicts() {
        let dir = std::env::temp_dir().join(format!(
            "g5-deadlines-buckets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_797_226_800.0;
        let file = dir.join(format!("{}.jsonl", hour_of(now)));
        let dl_sha = deadline_sha();
        {
            let mut w = std::io::BufWriter::new(std::fs::File::create(&file).unwrap());
            for i in 0..11_400usize {
                writeln!(w, "{}", serde_json::json!({"at": now - 590.0 + (i as f64) * 0.05, "op": "hook", "answer_sha256": "ok"})).unwrap();
            }
            for i in 0..400usize {
                writeln!(w, "{}", serde_json::json!({"at": now - 580.0 + (i as f64) * 1.4, "op": "chat.read", "answer_sha256": "ok"})).unwrap();
            }
            for i in 0..100usize {
                writeln!(w, "{}", serde_json::json!({"at": now - 580.0 + (i as f64) * 5.5, "op": "ping", "answer_sha256": "ok"})).unwrap();
            }
            for i in 0..100usize {
                let late = i < 10;
                writeln!(w, "{}", serde_json::json!({
                    "at": now - 570.0 + (i as f64) * 5.5,
                    "op": "cli.run",
                    "verb": "seat",
                    "answer_sha256": if late { dl_sha.as_str() } else { "ok" },
                })).unwrap();
            }
            w.flush().unwrap();
        }
        let look = LookSettings::defaults();
        let mut state = DeadlineState::default();
        derive(&mut state, now, &look, Some(&dir), Path::new("/nonexistent"), None);
        let row = items(&state, &look, now).into_iter().find(|i| i.item == NAME).expect("deadline item");
        assert_eq!(row.state, LayerState::Broken, "{row:?}");
        assert!(row.reading.contains("cli.run 10 of 100 (10%) [seat: 10]"), "{}", row.reading);
        let entries = state.retained_entries();
        let bytes = state.approx_heap_bytes();
        eprintln!("DEADLINES_BUCKET_MEM: entries={entries} approx_heap_bytes={bytes}");
        assert!(entries <= 120, "12,000 calls across 4 ops x 20 half-minute buckets must hold <= 120 entries, held {entries}");
        assert!(bytes < 16 * 1024, "12,000 calls must hold < 16 KiB heap, held {bytes} B");

        // Advance past window with 1 healthy call: expired buckets prune cleanly and verdict flips Ok.
        let later = now + 660.0;
        let file2 = dir.join(format!("{}.jsonl", hour_of(later)));
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&file2).unwrap();
        writeln!(f, "{}", serde_json::json!({"at": later - 5.0, "op": "ping", "answer_sha256": "ok"})).unwrap();
        drop(f);
        derive(&mut state, later, &look, Some(&dir), Path::new("/nonexistent"), None);
        let row2 = items(&state, &look, later).into_iter().find(|i| i.item == NAME).expect("deadline item");
        assert_eq!(row2.state, LayerState::Ok, "{row2:?}");
        assert!(row2.reading.contains("0 deadline(s) in 1 calls"), "{}", row2.reading);
        assert!(state.retained_entries() <= 4, "expired buckets must prune, held {}", state.retained_entries());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
