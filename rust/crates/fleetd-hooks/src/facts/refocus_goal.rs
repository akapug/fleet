//! The refocus goal resolved natively (gen3 `fleetd-rulehost/src/r1_facts.rs` after hotfix
//! 5268199cce74 "close ownerask.match and refocus.goal natively", with its same-day follow-ups):
//! `compaction.harness_goal`'s warm-cursor incremental `/goal` scan of the transcript
//! (`<session dir>/refocus_goal.json`, kept by the `keep_goal_cursor` effect) and
//! `compaction.ledger_goal`'s task-ledger fallback over `<state root>/<follow.ledger_file>`
//! through the task record fold (`fleetd_tasks::record::Record`, gen3's `FollowFold`).
//!
//! The reader never writes: the cursor goes back on the fact answer for the rule's
//! `keep_goal_cursor` effect, exactly as gen3's `refocus_turn_answer` carries it.
//!
//! The ledger fallback is what carries the frame question (`refocus.question`, owner 12-04) to a seat with no
//! harness `/goal`: without it, a seat with no `/goal` got no refocus line at all (scripts/frame-census, 12-09:
//! 7 of 9 seats due a refocus line got none since the 12-09 boot). A ledger that cannot prove its answer says no
//! line, as gen3's `goal_of` UNKNOWN does: it never defers the call, which would drop the rung's other prompt lines.

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::shell::is_py_space;
use serde_json::{Map, Value};

use super::LiveFactContext;

/// `compaction._scan_goal`'s needles (gen3 r1_facts.rs).
const GOAL_NEEDLE: &[u8] = b"\"goal_status\"";
const CLEAR_NEEDLE: &[u8] = b"Goal cleared after an unrecoverable error";
const GOAL_CHUNK: usize = 1 << 22;
const GOAL_BACK_INIT: u64 = 256 * 1024;
const GOAL_BACK_MAX: u64 = GOAL_CHUNK as u64;

type GoalState = Option<(String, Option<String>)>;
type MetState = Option<(Option<String>, String)>;

/// `compaction.py`'s `_one_line`: whitespace-folded.
fn py_one_line(text: &str) -> String {
    text.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// `compaction.py`'s `_when`: `"MM-DD HH:MMZ"` from an ISO stamp's positions, else "time UNKNOWN" (a stamp whose
/// positions fall inside a multi-byte character is UNKNOWN too, never a slice panic).
fn py_when(ts: Option<&str>) -> String {
    match ts.and_then(|s| Some((s.get(5..10)?, s.get(11..16)?))) {
        Some((d, t)) => format!("{d} {t}Z"),
        None => "time UNKNOWN".to_string(),
    }
}

/// `compaction.py`'s `_clip`: `n` chars, a ` [+N chars]` tail marker when longer.
fn py_clip(text: &str, n: usize, where_str: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= n {
        return text.to_string();
    }
    let tail = if where_str.is_empty() {
        format!(" [+{} chars]", chars.len() - n)
    } else {
        format!(" [+{} chars, whole at {where_str}]", chars.len() - n)
    };
    let tail_chars = tail.chars().count();
    let keep = n.saturating_sub(tail_chars);
    let prefix: String = chars[..keep].iter().collect();
    format!("{}…{tail}", prefix.trim_end_matches(is_py_space))
}

/// gen3 `json_str_or_empty`: the scalar's Python `str()`, "" for anything else.
fn json_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        _ => String::new(),
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// gen3 `goal_record`: one transcript line's `goal_status` attachment folded into the scan state.
/// Returns `true` when the line overwrote all four scan state variables (`goal`, `ended`, `cleared`, `met`).
fn goal_record(raw: &[u8], goal: &mut GoalState, ended: &mut Option<String>, cleared: &mut Option<Value>, met: &mut MetState) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else { return false };
    let Ok(doc) = serde_json::from_str::<Value>(text) else { return false };
    let Some(att) = doc.get("attachment").and_then(Value::as_object) else { return false };
    if att.get("type").and_then(Value::as_str) != Some("goal_status") {
        return false;
    }
    let ts = doc.get("timestamp").and_then(Value::as_str).map(str::to_string);
    if att.get("met").is_some_and(super::truthy) {
        let cond = py_one_line(&json_str_or_empty(att.get("condition")));
        *goal = None;
        *ended = ts.clone();
        *cleared = None;
        *met = Some((ts, cond));
        true
    } else {
        let raw_cond = json_str_or_empty(att.get("condition"));
        if !raw_cond.trim_matches(is_py_space).is_empty() {
            *goal = Some((py_one_line(&raw_cond), ts));
            *ended = None;
            *cleared = None;
            *met = None;
            true
        } else {
            false
        }
    }
}

/// gen3 `clear_record`: the harness's "Goal cleared after an unrecoverable error" informational line.
fn clear_record(raw: &[u8], cleared: &mut Option<Value>, met: &mut MetState) {
    if find_bytes(raw, CLEAR_NEEDLE).is_none() {
        return;
    }
    let Ok(text) = std::str::from_utf8(raw) else { return };
    let Ok(doc) = serde_json::from_str::<Value>(text) else { return };
    if doc.get("type").and_then(Value::as_str) != Some("system")
        || doc.get("subtype").and_then(Value::as_str) != Some("informational")
    {
        return;
    }
    let content = json_str_or_empty(doc.get("content"));
    if !content.starts_with("Goal cleared after an unrecoverable error") {
        return;
    }
    let (at, condition) = match met.take() {
        Some((at, cond)) => (at, cond),
        None => (doc.get("timestamp").and_then(Value::as_str).map(str::to_string), String::new()),
    };
    let mut obj = Map::new();
    obj.insert("at".into(), at.map(Value::from).unwrap_or(Value::Null));
    obj.insert("condition".into(), Value::from(condition));
    *cleared = Some(Value::Object(obj));
}

/// gen3 `scan_goal_range`: forward scan over whole lines in `[start, end)` of `f`, matching
/// `compaction._scan_goal`. Returns the state and the offset the cursor may resume at.
fn scan_goal_range(
    f: &mut fs::File,
    start: u64,
    end: u64,
    mut goal: GoalState,
    mut ended: Option<String>,
    mut cleared: Option<Value>,
    mut met: MetState,
) -> (GoalState, Option<String>, Option<Value>, MetState, u64) {
    let mut drop_first = false;
    if start > 0 && f.seek(SeekFrom::Start(start - 1)).is_ok() {
        let mut prev = [0u8; 1];
        if f.read(&mut prev).ok() == Some(1) {
            drop_first = prev[0] != b'\n';
        }
    }
    if f.seek(SeekFrom::Start(start)).is_err() {
        return (goal, ended, cleared, met, start);
    }
    let mut pos = start;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk_buf = vec![0u8; GOAL_CHUNK.min((end.saturating_sub(start) as usize).max(1))];
    while pos < end {
        let want = (end - pos).min(chunk_buf.len() as u64) as usize;
        let Ok(n) = f.read(&mut chunk_buf[..want]) else { break };
        if n == 0 {
            break;
        }
        pos += n as u64;
        buf.extend_from_slice(&chunk_buf[..n]);
        let Some(cut) = buf.iter().rposition(|&b| b == b'\n') else { continue };
        let whole_len = cut + 1;
        let rest = buf[whole_len..].to_vec();
        let whole = &buf[..whole_len];
        let mut lo = 0usize;
        if drop_first {
            if let Some(nl) = whole.iter().position(|&b| b == b'\n') {
                lo = nl + 1;
            }
            drop_first = false;
        }
        while lo < whole.len() {
            let slice = &whole[lo..];
            let goal_at = find_bytes(slice, GOAL_NEEDLE).map(|p| lo + p);
            let clear_at = find_bytes(slice, CLEAR_NEEDLE).map(|p| lo + p);
            let at = match (goal_at, clear_at) {
                (Some(a), Some(b)) => a.min(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => break,
            };
            let begin = whole[lo..at].iter().rposition(|&b| b == b'\n').map(|p| lo + p + 1).unwrap_or(lo);
            let stop = whole[at..].iter().position(|&b| b == b'\n').map(|p| at + p).unwrap_or(whole.len());
            let line = &whole[begin..stop];
            if Some(at) == goal_at {
                goal_record(line, &mut goal, &mut ended, &mut cleared, &mut met);
            } else {
                clear_record(line, &mut cleared, &mut met);
            }
            lo = stop.saturating_add(1);
        }
        buf = rest;
    }
    (goal, ended, cleared, met, pos.saturating_sub(buf.len() as u64))
}

/// Scan complete `\n`-terminated lines in `whole` for `GOAL_NEEDLE` / `CLEAR_NEEDLE`,
/// returning `(is_goal_first, line_bytes)` in forward order within `whole`.
fn collect_goal_hits(whole: &[u8]) -> Vec<(bool, Vec<u8>)> {
    let mut hits = Vec::new();
    let mut lo = 0usize;
    while lo < whole.len() {
        let slice = &whole[lo..];
        let goal_at = find_bytes(slice, GOAL_NEEDLE).map(|p| lo + p);
        let clear_at = find_bytes(slice, CLEAR_NEEDLE).map(|p| lo + p);
        let at = match (goal_at, clear_at) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let begin = whole[lo..at].iter().rposition(|&b| b == b'\n').map(|p| lo + p + 1).unwrap_or(lo);
        let stop = whole[at..].iter().position(|&b| b == b'\n').map(|p| at + p).unwrap_or(whole.len());
        hits.push((Some(at) == goal_at, whole[begin..stop].to_vec()));
        lo = stop.saturating_add(1);
    }
    hits
}

/// Cold scan walking backward from `size` down to `floor` in stepped chunks (`256 KiB -> 1 MiB -> 4 MiB`).
/// Stops as soon as a valid state-resetting `goal_status` line is found, since every valid `goal_record`
/// overwrites all four scan state variables (`goal`, `ended`, `cleared`, `met`).
/// Returns `(goal, ended, cleared, met, cursor_offset, lowest_read_offset)`.
fn scan_goal_backward(
    f: &mut fs::File,
    floor: u64,
    size: u64,
) -> (GoalState, Option<String>, Option<Value>, MetState, u64, u64) {
    if size <= floor {
        return (None, None, None, None, floor, size);
    }
    let mut cursor = size;
    let mut chunk_size = GOAL_BACK_INIT;
    let mut final_offset: Option<u64> = None;
    let mut carry_tail: Vec<u8> = Vec::new();
    let mut chunk_hits: Vec<Vec<(bool, Vec<u8>)>> = Vec::new();
    let mut lowest_read = size;

    while cursor > floor {
        let chunk_start = cursor.saturating_sub(chunk_size).max(floor);
        let want = (cursor - chunk_start) as usize;
        if f.seek(SeekFrom::Start(chunk_start)).is_err() {
            break;
        }
        let mut raw = vec![0u8; want];
        let mut got = 0usize;
        while got < want {
            match f.read(&mut raw[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => break,
            }
        }
        raw.truncate(got);
        lowest_read = chunk_start;
        if raw.is_empty() {
            break;
        }

        if final_offset.is_none() {
            let Some(last_nl) = raw.iter().rposition(|&b| b == b'\n') else {
                cursor = chunk_start;
                chunk_size = (chunk_size.saturating_mul(4)).min(GOAL_BACK_MAX);
                continue;
            };
            final_offset = Some(chunk_start + last_nl as u64 + 1);
            raw.truncate(last_nl + 1);
        }

        if !carry_tail.is_empty() {
            raw.extend_from_slice(&carry_tail);
            carry_tail.clear();
        }

        let whole: &[u8] = if chunk_start > floor {
            match raw.iter().position(|&b| b == b'\n') {
                Some(first_nl) => {
                    carry_tail = raw[..=first_nl].to_vec();
                    &raw[first_nl + 1..]
                }
                None => {
                    carry_tail = raw;
                    cursor = chunk_start;
                    chunk_size = (chunk_size.saturating_mul(4)).min(GOAL_BACK_MAX);
                    continue;
                }
            }
        } else {
            let mut drop_first = false;
            if floor > 0 && f.seek(SeekFrom::Start(floor - 1)).is_ok() {
                let mut prev = [0u8; 1];
                if f.read(&mut prev).ok() == Some(1) {
                    drop_first = prev[0] != b'\n';
                }
            }
            if drop_first {
                match raw.iter().position(|&b| b == b'\n') {
                    Some(first_nl) => &raw[first_nl + 1..],
                    None => &[],
                }
            } else {
                &raw[..]
            }
        };

        let mut hits = collect_goal_hits(whole);
        let mut reset_idx: Option<usize> = None;
        for (i, (is_goal, line)) in hits.iter().enumerate().rev() {
            if *is_goal {
                let (mut g, mut e, mut c, mut m) = (None, None, None, None);
                if goal_record(line, &mut g, &mut e, &mut c, &mut m) {
                    reset_idx = Some(i);
                    break;
                }
            }
        }
        if let Some(idx) = reset_idx {
            chunk_hits.push(hits.split_off(idx));
            break;
        }
        if !hits.is_empty() {
            chunk_hits.push(hits);
        }

        cursor = chunk_start;
        chunk_size = (chunk_size.saturating_mul(4)).min(GOAL_BACK_MAX);
    }

    let mut goal: GoalState = None;
    let mut ended: Option<String> = None;
    let mut cleared: Option<Value> = None;
    let mut met: MetState = None;
    for hits in chunk_hits.into_iter().rev() {
        for (is_goal, line) in hits {
            if is_goal {
                goal_record(&line, &mut goal, &mut ended, &mut cleared, &mut met);
            } else {
                clear_record(&line, &mut cleared, &mut met);
            }
        }
    }
    (goal, ended, cleared, met, final_offset.unwrap_or(floor), lowest_read)
}

/// gen3 `compaction.harness_goal`: warm-cursor incremental scan of `transcript`.
/// Returns (goal, ended, cleared, cursor-value); the cursor is what `keep_goal_cursor` stores.
pub(super) fn harness_goal(
    ctx: &LiveFactContext,
    transcript: &str,
    session: &str,
    scan_bytes: u64,
) -> (GoalState, Option<String>, Option<Value>, Option<Value>) {
    let cursor_path = crate::settle::session_dir(&ctx.global_dir, session).join("refocus_goal.json");
    let state: Map<String, Value> = fleetd_infra::fs::read_no_follow(&cursor_path, 1 << 20, false)
        .ok()
        .and_then(|(bytes, _)| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: an unread transcript has no harness /goal to say; the ledger fallback still answers.
    let Ok(mut f) = fleetd_infra::fs::open_no_follow(std::path::Path::new(transcript), &mut opts, true) else {
        return (None, None, None, None);
    };
    let Ok(meta) = f.metadata() else { return (None, None, None, None) };
    if !meta.is_file() {
        return (None, None, None, None);
    }
    let (dev, ino, size) = (meta.dev() as i64, meta.ino() as i64, meta.len());
    let offset_val = match state.get("offset") {
        Some(Value::Number(n)) if n.as_i64().is_some_and(|o| o >= 0 && (o as u64) <= size) => n.as_u64(),
        _ => None,
    };
    let warm = state.get("dev").and_then(Value::as_i64) == Some(dev)
        && state.get("ino").and_then(Value::as_i64) == Some(ino)
        && offset_val.is_some();
    let (goal, ended, cleared, met, offset) = if warm {
        let g = match state.get("goal") {
            Some(Value::Array(arr)) if arr.len() == 2 => {
                let cond = json_str_or_empty(arr.first());
                let ts = arr.get(1).and_then(Value::as_str).map(str::to_string);
                Some((cond, ts))
            }
            _ => None,
        };
        let e = state.get("ended").and_then(Value::as_str).map(str::to_string);
        let c = state.get("cleared").filter(|v| v.is_object()).cloned();
        let m = match state.get("met") {
            Some(Value::Array(arr)) if arr.len() == 2 => {
                let ts = arr.first().and_then(Value::as_str).map(str::to_string);
                let cond = json_str_or_empty(arr.get(1));
                Some((ts, cond))
            }
            _ => None,
        };
        let start = offset_val.unwrap();
        let (goal, ended, cleared, met, offset) = scan_goal_range(&mut f, start, size, g, e, c, m);
        if size >= fleetd_infra::fs::COLD_FADVISE_BYTES && offset > start {
            fleetd_infra::fs::fadvise_dontneed_range(&f, start, offset - start);
        }
        (goal, ended, cleared, met, offset)
    } else {
        let floor = size.saturating_sub(scan_bytes);
        let (goal, ended, cleared, met, offset, lowest_read) = scan_goal_backward(&mut f, floor, size);
        if size >= fleetd_infra::fs::COLD_FADVISE_BYTES && size > lowest_read {
            fleetd_infra::fs::fadvise_dontneed_range(&f, lowest_read, size - lowest_read);
        }
        (goal, ended, cleared, met, offset)
    };
    drop(f);
    let mut cur = Map::new();
    cur.insert("dev".into(), Value::from(dev));
    cur.insert("ino".into(), Value::from(ino));
    cur.insert("offset".into(), Value::from(offset as i64));
    cur.insert(
        "goal".into(),
        match &goal {
            Some((cond, ts)) => Value::Array(vec![
                Value::from(cond.as_str()),
                ts.as_deref().map(Value::from).unwrap_or(Value::Null),
            ]),
            None => Value::Null,
        },
    );
    cur.insert("ended".into(), ended.as_deref().map(Value::from).unwrap_or(Value::Null));
    cur.insert("cleared".into(), cleared.clone().unwrap_or(Value::Null));
    cur.insert(
        "met".into(),
        match &met {
            Some((ts, cond)) => Value::Array(vec![
                ts.as_deref().map(Value::from).unwrap_or(Value::Null),
                Value::from(cond.as_str()),
            ]),
            None => Value::Null,
        },
    );
    (goal, ended, cleared, Some(Value::Object(cur)))
}

// ---------------------------------------------------------------------------
// `compaction.ledger_goal`: the task-ledger fallback
// ---------------------------------------------------------------------------

/// gen3 `follow_ledger_status`: the ledger's state word as `carry.ledger_live_statuses` names it.
fn follow_ledger_status(state: &str) -> &str {
    match state {
        "open" | "orphaned" => "open",
        "active" | "late" | "met" => "in_progress",
        "done" => "closed",
        "abandoned" => "archived",
        other => other,
    }
}

fn task_val_str(val: Option<&Value>) -> &str {
    val.and_then(Value::as_str).unwrap_or("")
}

fn task_val_has_terminal_goal(row: &Map<String, Value>, terminal: &[String]) -> Option<bool> {
    match row.get("criteria_goal") {
        Some(v) if super::truthy(v) => match v {
            Value::Object(_) => Some(terminal.iter().any(|f| v.get(f.as_str()).is_some_and(super::truthy))),
            _ => None,
        },
        _ if row.get("kind").and_then(Value::as_str) == Some("goal") => Some(false),
        _ => None,
    }
}

/// gen3 `setting_words`: a settings array of trimmed non-empty strings; absent/null the default; any other
/// shape the empty list.
fn live_words(ctx: &LiveFactContext, key: &str, default: &[&str]) -> Vec<String> {
    match super::seat::live_setting(ctx, key) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
            .collect(),
        Some(Value::Null) | None => default.iter().map(|s| (*s).to_string()).collect(),
        _ => Vec::new(),
    }
}

fn live_str(ctx: &LiveFactContext, key: &str, default: &str) -> String {
    match super::seat::live_setting(ctx, key) {
        Some(Value::String(s)) if !s.is_empty() => s,
        _ => default.to_string(),
    }
}

/// Maximum warm task-record folds held per process (`follow_goal_cache`'s bound of eight).
const RECORD_CACHE_MAX: usize = 8;

static RECORD_CACHE: OnceLock<Mutex<HashMap<(PathBuf, String), fleetd_tasks::record::Record>>> = OnceLock::new();

/// One warm task-record fold per state root and ledger file (a changed `follow.ledger_file` opens a fresh fold),
/// gen3 `follow_goal_cache`'s bound of eight.
fn record_cache() -> &'static Mutex<HashMap<(PathBuf, String), fleetd_tasks::record::Record>> {
    RECORD_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Non-blocking heap census reading of the held `refocus_goal` task-record folds.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::{sampled, shallow_hash, take_sampled, HeapSize, Reading};
    let base = Reading::new(
        "hooks.refocus_goal.records",
        "facts/refocus_goal.rs:RECORD_CACHE",
        "follow_goal_cache bound",
    )
    .bound(RECORD_CACHE_MAX);
    let Some(cache) = RECORD_CACHE.get() else {
        return vec![base.entries(0).bytes(0)];
    };
    vec![base.read(cache, |r, held| {
        take_sampled();
        let mut est = false;
        let mut bytes: usize = shallow_hash(held);
        let node_slot = 11 * std::mem::size_of::<(String, Map<String, Value>)>()
            + 12 * std::mem::size_of::<usize>()
            + 16;
        for rec in held.values() {
            let count = rec.ids().count();
            let id_bytes = sampled(count, rec.ids(), String::heap_bytes);
            est |= take_sampled();
            let row_bytes = sampled(count, rec.records(), HeapSize::heap_bytes);
            est |= take_sampled();
            let tree_overhead = count.div_ceil(7).saturating_mul(node_slot);
            bytes = bytes
                .saturating_add(id_bytes)
                .saturating_add(row_bytes)
                .saturating_add(tree_overhead);
        }
        let out = r.entries(held.len()).bytes(bytes as u64);
        if est { out.estimate() } else { out }
    })]
}

/// Warm cached lookup of one task record's owner word for standalone/unbound contexts where duty 8's resident
/// `fleetd_tasks::Tasks` fold is not wired onto `LiveFactContext`. Keeps `RECORD_CACHE` incremental so repeated
/// `state.read` (`assigned`) checks never re-open and re-verify `follow.jsonl` from byte 0.
pub(super) fn cached_owner_of(root: &std::path::Path, subject: &str) -> Result<Option<String>, String> {
    let settings = fleetd_tasks::settings::Settings::load(root)?;
    let key = (root.to_path_buf(), settings.ledger_file.clone());
    let mut guard = record_cache().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= RECORD_CACHE_MAX && !guard.contains_key(&key) {
        guard.clear();
    }
    if !guard.contains_key(&key) {
        let rec = fleetd_tasks::record::Record::open(root, settings.clone())?;
        guard.insert(key.clone(), rec);
    }
    let record = guard.get_mut(&key).ok_or_else(|| "task record cache entry missing".to_owned())?;
    record.reread(settings);
    record.refresh()?;
    Ok(record.get(subject).map(|row| fleetd_tasks::record::owner_of(row).to_owned()))
}

fn pick_goal_from_rows(
    mine: Vec<&Map<String, Value>>,
    seat: &str,
    hot: &[String],
    terminal: &[String],
) -> Option<(String, String)> {
    let newest = mine.iter().copied().max_by(|a, b| task_val_str(a.get("ts")).cmp(task_val_str(b.get("ts"))));
    let mut best_goal: Option<&Map<String, Value>> = None;
    for r in &mine {
        let Some(is_terminal) = task_val_has_terminal_goal(r, terminal) else { continue };
        if is_terminal {
            continue;
        }
        if best_goal.is_none_or(|b| task_val_str(r.get("ts")) > task_val_str(b.get("ts"))) {
            best_goal = Some(r);
        }
    }
    let (chosen, how) = if let Some(r) = best_goal {
        (r, "the task ledger's goal row")
    } else {
        let mut top: Vec<(usize, &Map<String, Value>)> = mine
            .into_iter()
            .filter_map(|r| {
                let prio = task_val_str(r.get("priority"));
                hot.iter().position(|p| p == prio).map(|idx| (idx, r))
            })
            .collect();
        top.sort_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| task_val_str(b.1.get("ts")).cmp(task_val_str(a.1.get("ts"))))
        });
        match top.first() {
            Some((_, r)) => (*r, "the task ledger's hottest live row"),
            // no goal and no hot row: the seat's newest live row of any priority names what it is doing now, so the
            // frame question still has a step to ask about (owner 12-05 00:33Z, owner-word 03bbcd00)
            None => (newest?, "the task ledger's newest live row"),
        }
    };
    let id = task_val_str(chosen.get("id"));
    let status = follow_ledger_status(task_val_str(chosen.get("state")));
    let prio_s = task_val_str(chosen.get("priority"));
    let prio = if prio_s.is_empty() { "no priority" } else { prio_s };
    let title = task_val_str(chosen.get("title"));
    let label = if !title.is_empty() && title != id {
        title.to_string()
    } else {
        let next = task_val_str(chosen.get("next"));
        let act = if next.is_empty() { "not named" } else { next };
        format!("next: {act}")
    };
    let text = format!("{id} [{prio}, {status}] {}", py_one_line(&label));
    let source = format!("{how}, owner {seat}");
    Some((text, source))
}

/// gen3 `read_ledger_goal`: the seat's goal row, else its hottest live row, over the task record. None where the seat
/// has no live row, and where the ledger cannot prove its answer (gen3 `goal_of`'s UNKNOWN: no line, never a guess).
pub(super) fn ledger_goal(ctx: &LiveFactContext, seat: &str) -> Option<(String, String)> {
    if seat.is_empty() || ctx.global_dir.as_os_str().is_empty() {
        return None;
    }
    // the same shape fleetd-tasks' Settings admits: a plain file name beneath the state root
    let ledger_file = Some(live_str(ctx, "follow.ledger_file", "follow.jsonl"))
        .filter(|f| !f.is_empty() && !f.contains('/') && !f.starts_with('.'))?;
    let live: BTreeSet<String> = live_words(ctx, "carry.ledger_live_statuses", &["open", "in_progress"])
        .into_iter()
        .collect();
    let hot = live_words(ctx, "carry.ledger_hot_priorities", &["P0", "P1"]);
    let terminal = live_words(ctx, "refocus.goal_terminal_fields", &["superseded", "report_ref"]);

    let root = ctx.global_dir.clone();
    let mut settings = fleetd_tasks::settings::Settings::load(&root).ok()?;
    let keep_row = |r: &Map<String, Value>| {
        let state = task_val_str(r.get("state"));
        state != "done"
            && state != "abandoned"
            && task_val_str(r.get("owner")) == seat
            && live.contains(follow_ledger_status(state))
    };
    // When duty 8's resident task fold is bound to the same root and ledger file, read directly from it instead of
    // opening a second full-file `Record` copy over `follow.jsonl`.
    if let Some(tasks) = ctx.tasks.get() {
        if tasks.root() == root && settings.ledger_file == ledger_file {
            let owned = tasks.clean_rows_where(keep_row).ok()??;
            let mine: Vec<&Map<String, Value>> = owned.iter().collect();
            return pick_goal_from_rows(mine, seat, &hot, &terminal);
        }
    }
    settings.ledger_file = ledger_file.clone();
    let key = (root.clone(), ledger_file);
    let mut guard = record_cache().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= RECORD_CACHE_MAX && !guard.contains_key(&key) {
        guard.clear();
    }
    if !guard.contains_key(&key) {
        let rec = fleetd_tasks::record::Record::open(&root, settings.clone()).ok()?;
        guard.insert(key.clone(), rec);
    }
    let record = guard.get_mut(&key)?;
    // `Record::reread` keeps the ledger file the record was opened on (gen3 `Follow.path` is fixed at
    // construction, and the cache key names it); a fresh `Settings` read moves every other bound to the live values.
    record.reread(settings);
    if record.refresh().is_err() || record.unread() != 0 {
        return None;
    }
    let mine: Vec<&Map<String, Value>> = record.records().filter(|r| keep_row(r)).collect();
    pick_goal_from_rows(mine, seat, &hot, &terminal)
}

/// What the due branch of `refocus.turn` resolves: the rendered line pieces and the goal digest, plus the
/// warm-cursor value the answer carries even when no goal line is said (the scan still advanced).
pub(super) struct GoalAnswer {
    pub line: String,
    pub goal_digest: Option<String>,
}

pub(super) struct GoalResolution {
    pub goal: Option<GoalAnswer>,
    /// `(session, cursor)` for the answer's `cursor` field (the `keep_goal_cursor` effect's args).
    pub cursor: Option<(String, Value)>,
}

/// gen3 `read_refocus_turn`'s due branch: harness `/goal` by warm cursor, else the task ledger's goal (a call with no
/// transcript path still reads the ledger). `goal: None` is the empty line: no goal to say.
pub(super) fn resolve_goal(
    ctx: &LiveFactContext,
    session: &str,
    transcript: Option<&str>,
    scan_bytes: u64,
    last_cap: usize,
) -> GoalResolution {
    let (goal, ended, _cleared, cursor_val) = match transcript {
        Some(t) => harness_goal(ctx, t, session, scan_bytes),
        None => (None, None, None, None),
    };
    let cursor = cursor_val.map(|c| (session.to_string(), c));
    let question = live_str(ctx, "refocus.question", "");
    let q_trimmed = question.trim();
    let q_sep = if q_trimmed.is_empty() { "" } else { " " };
    if let Some((cond, ts)) = goal {
        let digest_input = format!("{cond}\0{}", ts.as_deref().unwrap_or(""));
        let goal_digest = Some(sha256_hex(digest_input.as_bytes()));
        let line = format!(
            "[fleet refocus] Goal: {} (the harness /goal, set {}).{q_sep}{q_trimmed}",
            py_clip(&cond, last_cap, ""),
            py_when(ts.as_deref())
        );
        return GoalResolution { goal: Some(GoalAnswer { line, goal_digest }), cursor };
    }
    // the seat the call resolves to (named, the chat roster's session binding, then the environment), as seat.rs's
    // other readers name it: a seat whose hook env lacks FLEET_CHAT_NAME still gets its ledger goal
    let seat = super::seat::resolved_seat(ctx).unwrap_or_default();
    let Some((goal_text, mut source)) = ledger_goal(ctx, &seat) else {
        return GoalResolution { goal: frame_line(ctx, &seat), cursor };
    };
    if let Some(ended_ts) = ended.as_deref() {
        source.push_str(&format!("; the harness /goal ended {} (met or cleared)", py_when(Some(ended_ts))));
    }
    let digest_input = format!("{goal_text}\0{source}");
    let goal_digest = Some(sha256_hex(digest_input.as_bytes()));
    let line = format!(
        "[fleet refocus] Goal: {} ({source}).{q_sep}{q_trimmed}",
        py_clip(&goal_text, last_cap, "")
    );
    GoalResolution { goal: Some(GoalAnswer { line, goal_digest }), cursor }
}

/// The refocus line for a seat with no goal on record (no harness `/goal`, no live task row the ledger proves): the frame
/// question alone, so it still reaches every seat every `refocus.every_turns` prompts (owner 12-05 00:33Z, owner-word
/// 03bbcd00: "every agent's first instinct all the time to question current framing ... make it fire earlier"). Its
/// words are `compaction.selfcheck_frame_text` (FOR one level up, PARTS, LAST GOOD, WITHOUT IT, the power-compaction
/// self-check's), else `refocus.question`; both emptied is no line.
fn frame_line(ctx: &LiveFactContext, seat: &str) -> Option<GoalAnswer> {
    let frame = live_str(ctx, "compaction.selfcheck_frame_text", "");
    let frame = frame.trim().trim_end_matches([';', '.', ',']).trim();
    let question = live_str(ctx, "refocus.question", "");
    let (frame, ask) = match (frame, question.trim()) {
        ("", "") => return None,
        ("", q) => (q.to_string(), "".to_string()),
        (f, _) => (format!("{f}."), "For your current step, ".to_string()),
    };
    let who = if seat.is_empty() { "this seat".to_string() } else { seat.to_string() };
    let line = format!("[fleet refocus] No goal named for {who} (no harness /goal, no live task row on the ledger). {ask}{frame}");
    let goal_digest = Some(sha256_hex(line.as_bytes()));
    Some(GoalAnswer { line, goal_digest })
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-refocus-hardening-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn harness_goal_does_not_block_on_fifo() {
        let dir = fresh_dir("fifo");
        let fifo = dir.join("transcript.jsonl");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        let dir_clone = dir.clone();
        let fifo_str = fifo.to_string_lossy().into_owned();
        let handle = std::thread::spawn(move || {
            let ctx = LiveFactContext::new(
                dir_clone.clone(),
                dir_clone,
                crate::facts::Scalars::from_payload_with_seat(crate::Event::PreToolUse, &Map::new(), None),
                Map::new(),
                BTreeMap::new(),
                BTreeMap::new(),
                crate::facts::FactCaps::default(),
                None,
            );
            let _ = tx.send(harness_goal(&ctx, &fifo_str, "sess-1", 4096));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok((goal, ended, cleared, cursor)) => {
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                assert!(goal.is_none() && ended.is_none() && cleared.is_none() && cursor.is_none());
            }
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("harness_goal blocked on FIFO");
            }
        }
    }

    #[cfg(target_os = "linux")]
    /// This thread's reads: the process's own count holds the tests running beside this one.
    fn thread_rchar() -> u64 {
        let text = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        text.lines()
            .find_map(|line| line.strip_prefix("rchar:"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .expect("rchar line in /proc/thread-self/io")
    }

    #[test]
    fn harness_goal_cold_scan_walks_backward_and_stops_at_newest_goal() {
        use std::io::Write;
        let dir = fresh_dir("cold-back");
        let transcript = dir.join("transcript.jsonl");
        let mut f = fs::File::create(&transcript).unwrap();
        let old_goal = serde_json::json!({
            "type": "attachment",
            "timestamp": "2026-12-15T10:00:00Z",
            "attachment": {"type": "goal_status", "met": false, "condition": "old goal from morning"}
        });
        writeln!(f, "{old_goal}").unwrap();
        let filler_line = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-15T12:00:00Z",
            "message": {"role": "assistant", "content": "x".repeat(4000)}
        })
        .to_string();
        for _ in 0..2050 {
            writeln!(f, "{filler_line}").unwrap();
        }
        let new_goal = serde_json::json!({
            "type": "attachment",
            "timestamp": "2026-12-15T16:00:00Z",
            "attachment": {"type": "goal_status", "met": false, "condition": "ship batch 62"}
        });
        writeln!(f, "{new_goal}").unwrap();
        for _ in 0..5 {
            writeln!(f, "{filler_line}").unwrap();
        }
        drop(f);
        let file_len = fs::metadata(&transcript).unwrap().len();
        assert!(file_len > 8 * 1024 * 1024, "expected >8 MiB transcript, got {file_len}");

        let ctx = LiveFactContext::new(
            dir.clone(),
            dir.clone(),
            crate::facts::Scalars::from_payload_with_seat(crate::Event::UserPromptSubmit, &Map::new(), None),
            Map::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            crate::facts::FactCaps::default(),
            None,
        );
        let path_str = transcript.to_string_lossy().into_owned();
        #[cfg(target_os = "linux")]
        let before = thread_rchar();
        let (goal, ended, cleared, cursor) = harness_goal(&ctx, &path_str, "sess-cold", 40 << 20);
        #[cfg(target_os = "linux")]
        let delta = thread_rchar().saturating_sub(before);
        #[cfg(target_os = "linux")]
        eprintln!("MEASURE harness_goal_cold_rchar={delta} B (transcript_len={file_len} B)");

        let _ = fs::remove_dir_all(&dir);
        assert_eq!(goal, Some(("ship batch 62".to_string(), Some("2026-12-15T16:00:00Z".to_string()))));
        assert!(ended.is_none());
        assert!(cleared.is_none());
        let cur = cursor.expect("cursor returned");
        assert_eq!(cur.get("offset").and_then(Value::as_u64), Some(file_len));
        #[cfg(target_os = "linux")]
        assert!(
            delta < 512 * 1024,
            "cold harness_goal read {delta} B of {file_len} B transcript (expected < 512 KiB by walking backward)"
        );
    }

    #[test]
    fn scan_goal_backward_matches_forward_across_met_clear_straddle_and_noop() {
        use std::io::Write;
        let dir = fresh_dir("back-eq");
        let transcript = dir.join("transcript.jsonl");
        let filler = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-15T12:00:00Z",
            "message": {"role": "assistant", "content": "y".repeat(4000)}
        })
        .to_string();

        // Case 1: met=true in an earlier chunk (straddling the 256 KiB boundary), followed by an
        // empty-condition no-op goal_status and a `Goal cleared after an unrecoverable error` in the tail chunk,
        // plus an incomplete trailing line without `\n`.
        {
            let mut f = fs::File::create(&transcript).unwrap();
            for _ in 0..80 {
                writeln!(f, "{filler}").unwrap();
            }
            let met_line = serde_json::json!({
                "type": "attachment",
                "timestamp": "2026-12-15T15:10:00Z",
                "attachment": {"type": "goal_status", "met": true, "condition": "finish parity"}
            });
            writeln!(f, "{met_line}").unwrap();
            // ~270 KiB of filler so `met_line` sits strictly before the first 256 KiB backward chunk.
            for _ in 0..68 {
                writeln!(f, "{filler}").unwrap();
            }
            let noop = serde_json::json!({
                "type": "attachment",
                "timestamp": "2026-12-15T15:20:00Z",
                "attachment": {"type": "goal_status", "met": false, "condition": "   "}
            });
            writeln!(f, "{noop}").unwrap();
            let cleared_line = serde_json::json!({
                "type": "system",
                "subtype": "informational",
                "timestamp": "2026-12-15T15:25:00Z",
                "content": "Goal cleared after an unrecoverable error: boom"
            });
            writeln!(f, "{cleared_line}").unwrap();
            f.write_all(b"partial-trailing-line-without-newline").unwrap();
        }
        let size = fs::metadata(&transcript).unwrap().len();
        for floor in [0u64, 50, size.saturating_sub(600_000), size.saturating_sub(50_000)] {
            let mut f1 = fs::File::open(&transcript).unwrap();
            let fwd = scan_goal_range(&mut f1, floor, size, None, None, None, None);
            let mut f2 = fs::File::open(&transcript).unwrap();
            let (bg, be, bc, bm, boff, _) = scan_goal_backward(&mut f2, floor, size);
            assert_eq!((bg, be, bc, bm, boff), fwd, "mismatch at floor={floor}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
