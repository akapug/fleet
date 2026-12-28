
use super::{append_jsonl, epoch_iso, jbool, jstr, ju64, now_epoch_f64, sha256_hex, strict_iso_epoch, Cfg};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::pyjson::dumps_value;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(crate) const FIRES_V: &str = "fires-v1";
const UNKNOWN: &str = "UNKNOWN";
const FLEETD_WRITER: &str = "fleetd";
const LEDGER_META: &str = "_fleet_inject_ledger";
const LEDGER_HEAD: &[u8] = b"# fleet-inject-ledger ";

type Span = (Option<i64>, Option<i64>);

pub(crate) struct FireLedger {
    rows: Vec<(i64, String, Value, Option<String>)>,
    state: String,
    duplicates: usize,
    malformed: Vec<Span>,
    conflicts: Vec<Span>,
    conflicting: Vec<(i64, i64, String, String, String)>,
    pending: Vec<Span>,
    oldest: Option<i64>,
}

struct SeatLog { state: String, turns: Vec<(f64, Value)>, malformed: Vec<Span>, oldest: Option<f64> }
struct FireLogs { state: String, seats: BTreeMap<String, SeatLog> }
struct ScoreLedger { turns: HashMap<String, Vec<(i64, Value)>>, state: String, malformed: Vec<Span>, oldest: Option<i64> }
pub(crate) struct FireSources { ledger: FireLedger, logs: FireLogs, scores: ScoreLedger }
struct JoinedLogs { matched: HashMap<usize, String>, lost: HashMap<String, Vec<i64>>, ambiguous: HashMap<String, Vec<i64>> }

/// Each whole line of one ledger generation, through one bounded window (`fleetd_infra::lines`), never the file in
/// one buffer: `each(index, line)` in file order, a line past the bound as [`OVER_LONG`] so every reader counts it
/// malformed. -> whether a partial last line was left (a whole read's non-empty tail) and the generation's state;
/// `each` is handed its mtime + 1. A read that fails midway is "unreadable", as a whole read's was, after the lines
/// before the fault were handed over.
fn gen_each(path: &Path, mut each: impl FnMut(usize, &[u8], Option<i64>)) -> (bool, &'static str) {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let fh = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (false, "missing"),
        Err(_) => return (false, "unreadable"),
    };
    let mtime = match fh.metadata() {
        Ok(meta) if meta.is_file() => meta.mtime() + 1,
        _ => return (false, "unreadable"),
    };
    let (mut index, mut tail) = (0usize, false);
    let read = fleetd_infra::lines::Lines::new(fh, 0).for_each(|line| {
        if !line.terminated {
            tail = true;
            return;
        }
        each(index, if line.over_long { OVER_LONG } else { line.bytes() }, Some(mtime));
        index += 1;
    });
    if read.is_err() { return (false, "unreadable"); }
    (tail, "ok")
}

/// What a line past `fleetd_infra::lines::LINE_MAX_BYTES` reads as: no JSON, so each reader counts it malformed.
const OVER_LONG: &[u8] = b"\0over-long";

fn is_lower_hex(s: &str) -> bool { !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

fn ledger_row(raw: &[u8]) -> Option<(Value, String, Option<String>)> {
    let val: Value = serde_json::from_str(std::str::from_utf8(raw).ok()?).ok()?;
    let mut obj = val.as_object()?.clone();
    let meta = if obj.len() == 3 && obj.contains_key("protocol") && obj.contains_key("attempt")
        && obj.get("row").is_some_and(Value::is_object)
    {
        let m = json!({ "protocol": obj.get("protocol").cloned().unwrap_or(Value::Null), "attempt": obj.get("attempt").cloned().unwrap_or(Value::Null) });
        obj = obj.remove("row")?.as_object()?.clone();
        Some(m)
    } else {
        obj.remove(LEDGER_META)
    };
    let (mut writer, mut attempt) = (None, None);
    if let Some(m) = meta {
        let mo = m.as_object()?;
        if mo.len() != 2 || mo.get("protocol").and_then(Value::as_i64) != Some(1) { return None; }
        let att = mo.get("attempt").and_then(Value::as_str)?;
        if !is_lower_hex(att) { return None; }
        writer = match att.len() { 16 => Some(FLEETD_WRITER), 32 => Some("early"), _ => return None };
        attempt = Some(att.to_string());
    }
    if obj.get("writer").and_then(Value::as_str) == Some(FLEETD_WRITER) { writer = Some(FLEETD_WRITER); }
    strict_iso_epoch(obj.get("ts").and_then(Value::as_str)?)?;
    if obj.get("session").is_some_and(|s| !s.is_string()) { return None; }
    if let Some(fired) = obj.get("fired") {
        let fm = fired.as_object()?;
        if !fm.values().all(|ids| ids.as_array().is_some_and(|a| a.iter().all(Value::is_string))) { return None; }
    }
    Some((Value::Object(obj), writer.unwrap_or("unmarked").to_string(), attempt))
}

fn parse_queue_name(name: &str) -> Option<(&str, &str)> {
    let (head, tail) = name.split_once('.')?;
    if head.len() != 32 || !is_lower_hex(head) { return None; }
    let ok = match tail {
        "intent" | "ready" => true,
        r if r.starts_with("inflight.") => { let id = &r[9..]; id.len() == 32 && is_lower_hex(id) }
        r if r.starts_with("committed.") => { let id = &r[10..]; id.len() == 32 && is_lower_hex(id) }
        r if r.starts_with("unknown.") => r[8..].split_once('.').is_some_and(|(id, why)| {
            id.len() == 32 && is_lower_hex(id) && !why.is_empty()
                && why.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }),
        _ => false,
    };
    ok.then_some((head, tail))
}

fn pending_attempts(cfg: &Cfg, path: &Path, committed: &HashSet<String>) -> Vec<Span> {
    let retired = strict_iso_epoch(&cfg.str("calibrate.old_writer_retired_at", ""));
    let queue = PathBuf::from(format!("{}.queue", path.display()));
    let entries = match std::fs::read_dir(&queue) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => return vec![(None, None)],
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
            Err(_) => return vec![(None, None)],
        }
    }
    let done: HashSet<String> = names.iter()
        .filter_map(|n| parse_queue_name(n).filter(|(_, t)| t.starts_with("committed.")).map(|(id, _)| id.to_string()))
        .collect();
    let mut out = Vec::new();
    for name in &names {
        if name.starts_with('.') { continue; }
        let parsed = parse_queue_name(name);
        if parsed.is_some_and(|(id, tail)| committed.contains(id) || done.contains(id) || tail.starts_with("committed.")) {
            continue;
        }
        match std::fs::symlink_metadata(queue.join(name)) {
            Ok(meta) => {
                let upper = match (parsed, retired) {
                    (Some(_), Some(ret)) if meta.file_type().is_file() && meta.mtime() < ret => Some(ret - 1),
                    _ => None,
                };
                out.push((None, upper));
            }
            Err(_) => out.push((None, None)),
        }
    }
    out
}

fn read_fire_ledger(cfg: &Cfg, path: &Path) -> FireLedger {
    let (mut rows, mut seen, mut states, mut duplicates) = (Vec::new(), HashMap::<String, (String, Value)>::new(), Vec::new(), 0usize);
    let (mut malformed, mut conflicts, mut conflicting) = (Vec::new(), Vec::new(), Vec::new());
    let early = PathBuf::from(format!("{}.1", path.display()));
    for gen in [&early, path] {
        let (tail, state) = gen_each(gen, |index, raw, mtime| {
            if index < 2 && raw.starts_with(LEDGER_HEAD) { return; }
            let Some((row, writer, attempt)) = ledger_row(raw) else { malformed.push((None, mtime)); return; };
            let ts_str = jstr(&row, "ts");
            let epoch = strict_iso_epoch(ts_str).unwrap_or(0);
            if let Some(att) = attempt.as_ref() {
                if let Some((pw, pr)) = seen.get(att) {
                    duplicates += 1;
                    if pw != &writer || pr != &row {
                        let pts = jstr(pr, "ts");
                        let pep = strict_iso_epoch(pts).unwrap_or(epoch);
                        let (lo, hi) = (pep.min(epoch), pep.max(epoch));
                        conflicts.push((Some(lo), Some(hi)));
                        conflicting.push((lo, hi, att.clone(), pts.to_string(), ts_str.to_string()));
                    }
                    return;
                }
                seen.insert(att.clone(), (writer.clone(), row.clone()));
            }
            rows.push((epoch, writer, row, attempt));
        });
        states.push(state);
        if tail { malformed.push((None, None)); }
    }
    let state = if states.contains(&"unreadable") { "unreadable" } else if states.get(1) == Some(&"missing") { "missing" } else { "ok" }.to_string();
    rows.sort_by_key(|r| r.0);
    let oldest = rows.first().map(|r| r.0);
    let committed: HashSet<String> = seen.keys().cloned().collect();
    let pending = pending_attempts(cfg, path, &committed);
    FireLedger { rows, state, duplicates, malformed, conflicts, conflicting, pending, oldest }
}

fn read_fire_logs(cfg: &Cfg) -> FireLogs {
    let dir = cfg.expand(&cfg.str("inject.fire_log_dir", "{global}/.state/whisper-fires"));
    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return FireLogs { state: "missing".into(), seats: BTreeMap::new() },
        Err(_) => return FireLogs { state: "unreadable".into(), seats: BTreeMap::new() },
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
            Err(_) => return FireLogs { state: "unreadable".into(), seats: BTreeMap::new() },
        }
    }
    names.sort();
    let mut seats = BTreeMap::new();
    for name in names {
        let Some(seat) = name.strip_suffix(".jsonl") else { continue; };
        let (mut turns, mut states, mut malformed) = (Vec::new(), Vec::new(), Vec::new());
        for gen in [dir.join(format!("{name}.1")), dir.join(&name)] {
            let (tail, state) = gen_each(&gen, |_, raw, mtime| {
                let parsed: Option<Value> = std::str::from_utf8(raw).ok().and_then(|s| serde_json::from_str(s).ok());
                let t = parsed.as_ref().and_then(|v| v.get("t")).and_then(|v| {
                    (!v.is_boolean()).then(|| v.as_f64().or_else(|| v.as_i64().map(|n| n as f64))).flatten()
                });
                let Some(t) = t else { malformed.push((None, mtime)); return; };
                let line = parsed.unwrap();
                if jstr(&line, "kind") == "check" { return; }
                if !line.get("session").is_some_and(Value::is_string) || !line.get("fired").is_some_and(Value::is_array) {
                    malformed.push((Some(t as i64), Some(t as i64 + 1)));
                } else {
                    turns.push((t, line));
                }
            });
            states.push(state);
            if tail { malformed.push((None, None)); }
        }
        turns.sort_by(|a, b| a.0.total_cmp(&b.0));
        let oldest = turns.first().map(|x| x.0);
        seats.insert(seat.to_string(), SeatLog {
            state: if states.contains(&"unreadable") { "unreadable" } else { "ok" }.into(),
            turns, malformed, oldest,
        });
    }
    FireLogs { state: "ok".into(), seats }
}

/// The store hints each prompt turn was sent, by session, oldest first: `(time, bare ids)`, one entry a turn that sent
/// any. The fire log is what names them: a hint's first delivery is its gloss alone, with no tag and no id, so the
/// transcript's text cannot say which hint it was.
pub(super) fn sent_hints(cfg: &Cfg) -> HashMap<String, Vec<(f64, Vec<String>)>> {
    let mut by_session: HashMap<String, Vec<(f64, Vec<String>)>> = HashMap::new();
    for (t, line) in read_fire_logs(cfg).seats.into_values().flat_map(|s| s.turns) {
        let ids: Vec<String> = line.get("fired").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|v| v.as_str()?.split_once(':'))
            .filter(|(kind, _)| matches!(*kind, "prior" | "heuristic" | "lexicon" | "reference"))
            .map(|(_, id)| id.to_string()).collect();
        if !ids.is_empty() { by_session.entry(jstr(&line, "session").to_string()).or_default().push((t, ids)); }
    }
    for turns in by_session.values_mut() { turns.sort_by(|a, b| a.0.total_cmp(&b.0)); }
    by_session
}

fn probability(v: &Value) -> bool {
    !v.is_boolean() && v.as_f64().or_else(|| v.as_i64().map(|n| n as f64)).is_some_and(|f| f.is_finite() && (0.0..=1.0).contains(&f))
}

fn score_ok(row: &Value) -> bool {
    let Some(obj) = row.as_object() else { return false; };
    if obj.get("ts").and_then(Value::as_str).and_then(strict_iso_epoch).is_none()
        || !obj.get("turn").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
    { return false; }
    let Some(scores) = obj.get("scores").and_then(Value::as_object) else { return false; };
    scores.values().all(probability)
        && (scores.is_empty() || obj.get("threshold").is_some_and(probability))
        && obj.get("keep").is_none_or(|v| v.as_array().is_some_and(|a| a.iter().all(Value::is_string)))
}

fn read_scores(path: &Path) -> ScoreLedger {
    let (mut turns, mut states, mut malformed, mut oldest) = (HashMap::<String, Vec<(i64, Value)>>::new(), Vec::new(), Vec::new(), None::<i64>);
    let early = PathBuf::from(format!("{}.1", path.display()));
    for gen in [&early, path] {
        let (tail, state) = gen_each(gen, |_, raw, mtime| {
            if raw.iter().all(u8::is_ascii_whitespace) { return; }
            let parsed: Option<Value> = std::str::from_utf8(raw).ok().and_then(|s| serde_json::from_str(s).ok());
            let Some(at) = parsed.as_ref().and_then(|v| v.get("ts")).and_then(Value::as_str).and_then(strict_iso_epoch) else {
                malformed.push((None, mtime));
                return;
            };
            oldest = Some(oldest.map_or(at, |o| o.min(at)));
            let row = parsed.unwrap();
            if jstr(&row, "ev") != "score" { return; }
            if !score_ok(&row) { malformed.push((Some(at), Some(at + 1))); return; }
            if let Some(turn) = row.get("turn").and_then(Value::as_str) {
                turns.entry(turn.to_string()).or_default().push((at, row));
            }
        });
        states.push(state);
        if tail { malformed.push((None, None)); }
    }
    let state = if states.contains(&"unreadable") { "unreadable" } else if states.get(1) == Some(&"missing") { "missing" } else { "ok" }.to_string();
    ScoreLedger { turns, state, malformed, oldest }
}

fn score_at<'a>(scores: &'a ScoreLedger, turn: &str, end: i64) -> Option<&'a Value> {
    let (mut best, mut best_at) = (None, None);
    for (at, row) in scores.turns.get(turn)? {
        if *at < end && best_at.is_none_or(|b| *at >= b) { best = Some(row); best_at = Some(*at); }
    }
    best
}

fn contextual_fires(row: &Value) -> Vec<String> {
    let Some(fired) = row.get("fired").and_then(Value::as_object) else { return Vec::new(); };
    let mut out: Vec<String> = fired.get("jit").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    if let Some(rf) = fired.get("reflex").and_then(Value::as_array) {
        out.extend(rf.iter().filter_map(Value::as_str).map(|s| format!("reflex:{s}")));
    }
    out
}

fn bare_id(k: &str) -> &str { k.split_once(':').map_or(k, |(_, rest)| rest) }

fn judged(fire_ids: &[String], score_row: &Value) -> (usize, usize) {
    let threshold = score_row.get("threshold").and_then(Value::as_f64);
    let raw = score_row.get("scores").and_then(Value::as_object);
    let (mut scores, mut ambiguous) = (HashMap::<String, f64>::new(), HashSet::<String>::new());
    if let Some(raw_map) = raw {
        for (k, v) in raw_map {
            let Some(val) = v.as_f64() else { continue; };
            if k.starts_with("reflex:") { continue; }
            let b = bare_id(k).to_string();
            if scores.contains_key(&b) { ambiguous.insert(b.clone()); }
            scores.insert(b, val);
        }
    }
    for k in &ambiguous { scores.remove(k); }
    let mut kept: HashSet<String> = HashSet::new();
    if let Some(keep) = score_row.get("keep").and_then(Value::as_array) {
        for k in keep.iter().filter_map(Value::as_str) {
            if !k.starts_with("reflex:") { kept.insert(bare_id(k).to_string()); }
            kept.insert(k.to_string());
        }
    }
    if let Some(th) = threshold {
        for (k, v) in &scores { if *v >= th { kept.insert(k.clone()); } }
    }
    if let Some(raw_map) = raw {
        for (k, v) in raw_map {
            if let Some(val) = v.as_f64() {
                scores.insert(k.clone(), val);
                if threshold.is_some_and(|th| val >= th) { kept.insert(k.clone()); }
            }
        }
    }
    let (mut scored, mut dropped) = (0usize, 0usize);
    for ident in fire_ids {
        if scores.contains_key(ident) {
            scored += 1;
            if !kept.contains(ident) { dropped += 1; }
        }
    }
    (scored, dropped)
}

fn turn_key(v: &Value) -> (String, String, String) {
    let s = |k: &str| match v.get(k) {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    (s("session"), s("turn"), s("arrival"))
}

/// Window (seconds) matching a seat fire-log entry to its inject-ledger row on session/turn/arrival.
const FIRE_JOIN_S: f64 = 10.0;
/// Settle margin (seconds) after an interval's end so in-flight turns land before recording.
const FIRES_SETTLE_S: f64 = 120.0;
/// Path template of the shared inject ledger read by the fire census.
const FIRE_LEDGER_TEMPLATE: &str = "{global}/.state/inject-ledger.jsonl";
/// Path template of the relevance score ledger joined by the fire census.
const RELEVANCE_LEDGER_TEMPLATE: &str = "{global}/.state/relevance-ledger.jsonl";
/// Alignment anchor UTC timestamp for fire-census intervals.
const FIRES_ANCHOR: &str = "2026-11-02T19:21:57Z";
/// Length of one fire-census interval in seconds.
const FIRES_INTERVAL_S: i64 = 3600;
/// Hours of fire-census history backfilled when the record is empty or stale.
const FIRES_BACKFILL_H: f64 = 24.0;
/// Hours of recorded fire-census intervals re-checked for late-arriving rows.
const FIRES_REVISE_H: f64 = 24.0;

fn match_fire_logs(ledger: &FireLedger, logs: &FireLogs) -> JoinedLogs {
    let join_s = FIRE_JOIN_S;
    let mut by_attempt: HashMap<&str, usize> = HashMap::new();
    let mut by_key: HashMap<(String, String, String), Vec<(i64, usize)>> = HashMap::new();
    for (n, (at, writer, row, attempt)) in ledger.rows.iter().enumerate() {
        if writer != FLEETD_WRITER { continue; }
        if let Some(att) = attempt.as_deref() { by_attempt.insert(att, n); }
        by_key.entry(turn_key(row)).or_default().push((*at, n));
    }
    let (mut matched, mut lost, mut ambiguous, mut keyed) = (HashMap::new(), HashMap::<String, Vec<i64>>::new(), HashMap::<String, Vec<i64>>::new(), Vec::new());
    for (seat, log) in &logs.seats {
        for (t, line) in &log.turns {
            if let Some(att) = line.get("attempt").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                match by_attempt.get(att) {
                    Some(&n) if !matched.contains_key(&n) => { matched.insert(n, seat.clone()); }
                    _ => lost.entry(seat.clone()).or_default().push(*t as i64),
                }
            } else {
                keyed.push((seat.as_str(), *t, line));
            }
        }
    }
    let (mut fits, mut claims) = (Vec::with_capacity(keyed.len()), HashMap::<usize, usize>::new());
    for &(_, t, line) in &keyed {
        let fit: Vec<usize> = by_key.get(&turn_key(line)).into_iter().flatten()
            .filter_map(|&(at, n)| ((0.0..join_s).contains(&(t - at as f64)) && !matched.contains_key(&n)).then_some(n))
            .collect();
        for &n in &fit { *claims.entry(n).or_insert(0) += 1; }
        fits.push(fit);
    }
    for ((seat, t, _), fit) in keyed.into_iter().zip(fits) {
        if fit.is_empty() { lost.entry(seat.to_string()).or_default().push(t as i64); }
        else if fit.len() == 1 && claims.get(&fit[0]) == Some(&1) { matched.insert(fit[0], seat.to_string()); }
        else { ambiguous.entry(seat.to_string()).or_default().push(t as i64); }
    }
    JoinedLogs { matched, lost, ambiguous }
}

fn span_overlaps(span: Span, start: i64, end: i64) -> bool { span.0.is_none_or(|lo| lo < end) && span.1.is_none_or(|hi| hi >= start) }
fn round6(v: f64) -> f64 { (v * 1_000_000.0).round() / 1_000_000.0 }

fn fire_interval(start: i64, end: i64, sources: &FireSources, joined: &JoinedLogs, now: f64) -> Value {
    let (ledger, logs, scores) = (&sources.ledger, &sources.logs, &sources.scores);
    let mut why: Vec<String> = Vec::new();
    if ledger.state != "ok" { why.push(format!("fire ledger {}", ledger.state)); }
    else if ledger.oldest.is_none_or(|o| o > start) {
        why.push(format!("fire ledger retained only from {}", ledger.oldest.map_or_else(|| "nothing".into(), epoch_iso)));
    }
    let bad = ledger.malformed.iter().filter(|&&s| span_overlaps(s, start, end)).count();
    if bad > 0 { why.push(format!("{bad} unreadable fire-ledger line(s) could be stamped here")); }
    let conflicts = ledger.conflicts.iter().filter(|&&s| span_overlaps(s, start, end)).count();
    if conflicts > 0 {
        why.push(format!("{conflicts} conflicting fire-ledger attempt(s) could be stamped here"));
        for (lo, hi, a, t1, t2) in &ledger.conflicting {
            if span_overlaps((Some(*lo), Some(*hi)), start, end) { why.push(format!("attempt {a}: its rows stamped {t1} and {t2} differ")); }
        }
    }
    let pending = ledger.pending.iter().filter(|&&s| span_overlaps(s, start, end)).count();
    if pending > 0 { why.push(format!("{pending} old-writer attempt(s) pending in the ledger queue could be stamped here")); }
    if logs.state == "unreadable" { why.push("fire-log directory unreadable".into()); }
    let mut seats = Map::new();
    for (seat, log) in &logs.seats {
        let turns = log.turns.iter().filter(|(t, _)| *t >= start as f64 && *t < end as f64).count();
        let gone = joined.lost.get(seat).into_iter().flatten().filter(|&&t| t >= start && t < end).count();
        let unsure = joined.ambiguous.get(seat).into_iter().flatten().filter(|&&t| t >= start && t < end).count();
        let spoiled = log.malformed.iter().filter(|&&s| span_overlaps(s, start, end)).count();
        seats.insert(seat.clone(), json!({
            "state": log.state, "oldest": log.oldest.map(|o| epoch_iso(o as i64)),
            "turns": turns, "matched": turns.saturating_sub(gone + unsure),
            "ambiguous": unsure, "ledger_lost": gone, "malformed": spoiled
        }));
        if log.state != "ok" { why.push(format!("seat {seat} fire log unreadable")); }
        if gone > 0 { why.push(format!("{gone} turn(s) only in seat {seat}'s fire log: the ledger lost them, their jit/pinned split is unknown")); }
        if unsure > 0 { why.push(format!("{unsure} turn(s) in seat {seat}'s fire log fit more than one ledger row, or share one")); }
        if spoiled > 0 { why.push(format!("{spoiled} unreadable line(s) in seat {seat}'s fire log could be stamped here")); }
    }
    if scores.state != "ok" { why.push(format!("relevance ledger {}", scores.state)); }
    else if scores.oldest.is_none_or(|o| o > start) {
        why.push(format!("relevance ledger retained only from {}", scores.oldest.map_or_else(|| "nothing".into(), epoch_iso)));
    }
    let bad_scores = scores.malformed.iter().filter(|&&s| span_overlaps(s, start, end)).count();
    if bad_scores > 0 { why.push(format!("{bad_scores} unreadable relevance line(s) could be stamped here")); }
    if (end as f64) > now - FIRES_SETTLE_S { why.push("interval not yet closed".into()); }

    let mut writers: BTreeMap<String, (usize, usize, usize, BTreeSet<String>, usize)> = BTreeMap::new();
    let (mut fires_n, mut scored_n, mut dropped_n, mut rows_here, mut rows_with_fired) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let pos = ledger.rows.partition_point(|r| r.0 < start);
    for (n, (at, writer, row, _)) in ledger.rows.iter().enumerate().skip(pos) {
        if *at >= end { break; }
        rows_here += 1;
        if row.get("fired").is_some_and(Value::is_object) { rows_with_fired += 1; }
        let w = writers.entry(writer.clone()).or_default();
        w.0 += 1;
        if joined.matched.contains_key(&n) { w.4 += 1; }
        let sess = jstr(row, "session");
        if !sess.is_empty() { w.3.insert(sess.to_string()); }
        let ids = contextual_fires(row);
        if ids.is_empty() { continue; }
        let turn = row.get("contextual_relevance").or_else(|| row.get("relevance"))
            .and_then(|o| o.get("turn")).and_then(|v| match v {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(num) => Some(num.to_string()),
                _ => None,
            });
        let (s, d) = turn.as_deref().and_then(|t| score_at(scores, t, end)).map(|sr| judged(&ids, sr)).unwrap_or((0, 0));
        w.1 += ids.len(); w.2 += s;
        fires_n += ids.len(); scored_n += s; dropped_n += d;
    }
    if rows_here > 0 && rows_with_fired == 0 {
        why.push(format!("{rows_here} ledger row(s) in this interval carry no fired block, so their jit/reflex fires are not measured"));
    }
    let mut writers_map = Map::new();
    for (k, (rows, fires, scored, sessions, witnessed)) in writers {
        writers_map.insert(k, json!({ "rows": rows, "fires": fires, "scored": scored, "sessions": sessions.len(), "witnessed": witnessed }));
    }
    let complete = why.is_empty();
    let unknown = fires_n.saturating_sub(scored_n);
    let fired = if complete {
        json!({
            "fires": fires_n, "scored": scored_n, "dropped": dropped_n, "unknown": unknown,
            "share": if scored_n > 0 { json!(round6(dropped_n as f64 / scored_n as f64)) } else { json!(UNKNOWN) },
            "bounds": if fires_n > 0 { json!([round6(dropped_n as f64 / fires_n as f64), round6((dropped_n + unknown) as f64 / fires_n as f64)]) } else { json!(UNKNOWN) }
        })
    } else {
        json!({ "fires": UNKNOWN, "scored": UNKNOWN, "dropped": UNKNOWN, "unknown": UNKNOWN, "share": UNKNOWN, "bounds": UNKNOWN })
    };
    let interval = json!({ "start": epoch_iso(start), "end": epoch_iso(end) });
    let coverage = json!({
        "writers": writers_map, "seats": seats,
        "ledger": { "state": ledger.state, "malformed": bad, "pending": pending, "duplicates": ledger.duplicates, "conflicts": conflicts },
        "relevance": { "state": scores.state, "malformed": bad_scores }
    });
    let id_doc = json!({ "v": FIRES_V, "interval": interval, "complete": complete, "fired": fired, "coverage": coverage, "why": why });
    let id = sha256_hex(&dumps_value(&id_doc, None, true))[..16].to_string();
    json!({
        "v": FIRES_V, "interval": interval, "complete": complete, "sealed": false,
        "fired": fired, "coverage": coverage, "why": why, "id": id, "read_at": epoch_iso(now as i64)
    })
}

fn fire_sources(cfg: &Cfg) -> FireSources {
    FireSources {
        ledger: read_fire_ledger(cfg, &cfg.expand(FIRE_LEDGER_TEMPLATE)),
        logs: read_fire_logs(cfg),
        scores: read_scores(&cfg.expand(RELEVANCE_LEDGER_TEMPLATE)),
    }
}

const MAX_INTERVAL_ENDS: usize = 100_000;

fn interval_ends(since: f64, until: f64) -> (Vec<i64>, i64) {
    let anchor = strict_iso_epoch(FIRES_ANCHOR).unwrap_or(0);
    let step = FIRES_INTERVAL_S;
    if !since.is_finite() || !until.is_finite() || until < since {
        return (Vec::new(), step);
    }
    let since_i = since.floor() as i64;
    let end_i = until.floor() as i64;
    let Some(cur_start) = since_i
        .checked_sub(anchor)
        .and_then(|d| d.div_euclid(step).checked_add(1))
        .and_then(|k| k.checked_mul(step))
        .and_then(|off| anchor.checked_add(off))
    else {
        return (Vec::new(), step);
    };
    let mut cur = cur_start;
    let mut out = Vec::new();
    while cur <= end_i && out.len() < MAX_INTERVAL_ENDS {
        out.push(cur);
        match cur.checked_add(step) {
            Some(next) => cur = next,
            None => break,
        }
    }
    (out, step)
}

fn fire_census(cfg: &Cfg, since: f64, until: f64, sources: Option<&FireSources>, now: f64, ends: Option<&[i64]>) -> Vec<Value> {
    let owned;
    let src = match sources { Some(s) => s, None => { owned = fire_sources(cfg); &owned } };
    let joined = match_fire_logs(&src.ledger, &src.logs);
    let (grid, step) = interval_ends(since, until);
    ends.unwrap_or(&grid).iter().map(|&e| fire_interval(e - step, e, src, &joined, now)).collect()
}

fn read_fire_records(cfg: &Cfg) -> Vec<Value> {
    let bytes = match fleetd_infra::fs::read_regular(&cfg.state_path("fires.jsonl")) {
        Ok(b) => b,
        Err(_) => return Vec::new(),
    };
    bytes.split(|&b| b == b'\n').filter(|raw| !raw.is_empty())
        .filter_map(|raw| serde_json::from_slice::<Value>(raw).ok())
        .filter(|r| jstr(r, "v") == FIRES_V && r.get("interval").is_some_and(Value::is_object))
        .collect()
}

fn latest_fire_records(records: &[Value]) -> HashMap<String, (Value, usize)> {
    let mut out: HashMap<String, (Value, usize)> = HashMap::new();
    for r in records {
        if let Some(end) = r.get("interval").and_then(|i| i.get("end")).and_then(Value::as_str) {
            let rev = out.get(end).map_or(0, |(_, n)| n + 1);
            out.insert(end.to_string(), (r.clone(), rev));
        }
    }
    out
}

pub(crate) fn record_fires(cfg: &Cfg, now: Option<f64>, sources: Option<&FireSources>) -> Vec<Value> {
    let now = now.unwrap_or_else(now_epoch_f64);
    let records = read_fire_records(cfg);
    let latest = latest_fire_records(&records);
    let owned;
    let src = match sources { Some(s) => s, None => { owned = fire_sources(cfg); &owned } };
    let last = latest.keys().filter_map(|e| strict_iso_epoch(e)).max().unwrap_or(0) as f64;
    let since = last.max(now - FIRES_BACKFILL_H * 3600.0);
    let until = now - FIRES_SETTLE_S;
    let mut new = if until > since { fire_census(cfg, since, until, Some(src), now, None) } else { Vec::new() };
    let step = FIRES_INTERVAL_S;
    let floor = (now - FIRES_REVISE_H * 3600.0)
        .max(src.ledger.oldest.map_or(now, |o| o as f64))
        .max(src.scores.oldest.map_or(now, |o| o as f64));
    let mut again: Vec<i64> = latest.keys().filter_map(|e| strict_iso_epoch(e)).filter(|&e| (e - step) as f64 >= floor).collect();
    again.sort_unstable();
    if !again.is_empty() {
        for mut rec in fire_census(cfg, 0.0, 0.0, Some(src), now, Some(&again)) {
            if let Some(end) = rec.get("interval").and_then(|i| i.get("end")).and_then(Value::as_str) {
                if let Some((prior, _)) = latest.get(end) {
                    if rec.get("id") != prior.get("id") {
                        if let Some(o) = rec.as_object_mut() { o.insert("revises".into(), prior.get("id").cloned().unwrap_or(Value::Null)); }
                        new.push(rec);
                    }
                }
            }
        }
    }
    let _ = append_jsonl(&cfg.state_path("fires.jsonl"), &new);
    new
}

fn compare_fires(cfg: &Cfg, end_a: &str, end_b: &str, now: f64) -> Value {
    let recs = read_fire_records(cfg);
    let latest = latest_fire_records(&recs);
    let mut owned_src: Option<FireSources> = None;
    let (mut got, mut revised) = (Vec::with_capacity(2), Vec::with_capacity(2));
    for end in [end_a, end_b] {
        let Some(epoch) = strict_iso_epoch(end) else {
            got.push(json!({ "interval": { "end": end }, "complete": false, "why": ["not an instant"], "fired": {} }));
            revised.push(0);
            continue;
        };
        if let Some((rec, n)) = latest.get(&epoch_iso(epoch)) {
            got.push(rec.clone());
            revised.push(*n);
        } else {
            let src = owned_src.get_or_insert_with(|| fire_sources(cfg));
            got.push(fire_census(cfg, 0.0, 0.0, Some(src), now, Some(&[epoch])).into_iter().next().unwrap_or_else(|| json!({})));
            revised.push(0);
        }
    }
    let (before, after) = (&got[0], &got[1]);
    let mut why = Vec::new();
    for (side, rec) in [("before", before), ("after", after)] {
        if !jbool(rec, "complete") {
            let end_s = rec.get("interval").and_then(|i| i.get("end")).and_then(Value::as_str).unwrap_or("");
            let rs: Vec<&str> = rec.get("why").and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect()).filter(|v: &Vec<&str>| !v.is_empty())
                .unwrap_or_else(|| vec!["incomplete"]);
            for w in rs { why.push(format!("{side} {end_s}: {w}")); }
        }
    }
    let mut out = json!({
        "v": FIRES_V, "before": before.get("interval").cloned().unwrap_or(Value::Null),
        "after": after.get("interval").cloned().unwrap_or(Value::Null),
        "verdict": UNKNOWN, "why": why, "sealed": false, "revisions": revised
    });
    if !out["why"].as_array().is_none_or(Vec::is_empty) { return out; }
    let b = before.get("fired").and_then(|f| f.get("bounds")).cloned().unwrap_or(json!(UNKNOWN));
    let a = after.get("fired").and_then(|f| f.get("bounds")).cloned().unwrap_or(json!(UNKNOWN));
    if let Some(obj) = out.as_object_mut() {
        obj.insert("bounds_before".into(), b.clone());
        obj.insert("bounds_after".into(), a.clone());
        obj.insert("share_before".into(), before.get("fired").and_then(|f| f.get("share")).cloned().unwrap_or(json!(UNKNOWN)));
        obj.insert("share_after".into(), after.get("fired").and_then(|f| f.get("share")).cloned().unwrap_or(json!(UNKNOWN)));
        let pair = |v: &Value| v.as_array().and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
        match (pair(&b), pair(&a)) {
            (Some((b0, b1)), Some((a0, a1))) => {
                let b_unk = before.get("fired").map_or(0, |f| ju64(f, "unknown"));
                let a_unk = after.get("fired").map_or(0, |f| ju64(f, "unknown"));
                if a1 < b0 { obj.insert("verdict".into(), json!("decline")); }
                else if a0 > b1 { obj.insert("verdict".into(), json!("rise")); }
                else if (a0 - b0).abs() < 1e-12 && (a1 - b1).abs() < 1e-12 && b_unk == 0 && a_unk == 0 { obj.insert("verdict".into(), json!("flat")); }
                else { obj.insert("why".into(), json!(["the bounds overlap"])); }
            }
            _ => { obj.insert("why".into(), json!(["an interval has no fires"])); }
        }
    }
    out
}

fn fires_line(rec: &Value) -> String {
    let complete = jbool(rec, "complete");
    let end = rec.get("interval").and_then(|i| i.get("end")).and_then(Value::as_str).unwrap_or("");
    let mut head = format!("{end}  {}", if complete { "complete" } else { "UNKNOWN " });
    if complete {
        if let Some(fm) = rec.get("fired").and_then(Value::as_object) {
            let b_str = fm.get("bounds").and_then(Value::as_array)
                .and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)))
                .map(|(lo, hi)| format!("{:.1}-{:.1}%", 100.0 * lo, 100.0 * hi)).unwrap_or_else(|| UNKNOWN.into());
            head.push_str(&format!(
                "  fires {} scored {} dropped {} unknown {} bounds {b_str}",
                fm.get("fires").unwrap_or(&json!(UNKNOWN)), fm.get("scored").unwrap_or(&json!(UNKNOWN)),
                fm.get("dropped").unwrap_or(&json!(UNKNOWN)), fm.get("unknown").unwrap_or(&json!(UNKNOWN)),
            ));
        }
    }
    let cov = rec.get("coverage").and_then(Value::as_object);
    let read_parts: Vec<String> = cov.and_then(|c| c.get("writers")).and_then(Value::as_object)
        .map(|ws| ws.iter().map(|(w, v)| format!("{w} {} rows {} fires {} scored", ju64(v, "rows"), ju64(v, "fires"), ju64(v, "scored"))).collect())
        .unwrap_or_default();
    let seats_parts: Vec<String> = cov.and_then(|c| c.get("seats")).and_then(Value::as_object)
        .map(|sm| sm.iter().filter(|(_, v)| ju64(v, "turns") > 0 || jstr(v, "state") != "ok")
            .map(|(s, v)| {
                let st = jstr(v, "state");
                format!("{s} {}/{}{}", ju64(v, "matched"), ju64(v, "turns"), if st == "ok" { String::new() } else { format!(" {st}") })
            }).collect()).unwrap_or_default();
    let mut out = format!("{head} | read: {}", if read_parts.is_empty() { "no ledger rows".to_string() } else { read_parts.join("; ") });
    if !seats_parts.is_empty() { out.push_str(&format!(" | fire logs (matched/turns): {}", seats_parts.join(", "))); }
    if let Some(why) = rec.get("why").and_then(Value::as_array) {
        let ws: Vec<&str> = why.iter().filter_map(Value::as_str).collect();
        if !ws.is_empty() { out.push_str(&format!(" | why: {}", ws.join("; "))); }
    }
    out
}

pub(crate) fn fires_cli(cfg: &Cfg, hours: Option<f64>, compare: Option<&(String, String)>, as_json: bool, now: f64, out: &mut dyn Write) -> i32 {
    if let Some((a, b)) = compare {
        let got = compare_fires(cfg, a, b, now);
        if as_json {
            let _ = writeln!(out, "{}", dumps_value(&got, Some(1), false));
        } else {
            let why_s = got.get("why").and_then(Value::as_array)
                .map(|arr| { let p: Vec<&str> = arr.iter().filter_map(Value::as_str).collect(); if p.is_empty() { String::new() } else { format!(" ({})", p.join("; ")) } })
                .unwrap_or_default();
            let rev = |i| got.get("revisions").and_then(|r| r.get(i)).and_then(Value::as_u64).unwrap_or(0);
            let _ = writeln!(
                out, "{FIRES_V} {} -> {}: {}{why_s} (unsealed; revisions {}/{})",
                got.get("before").and_then(|x| x.get("end")).and_then(Value::as_str).unwrap_or(""),
                got.get("after").and_then(|x| x.get("end")).and_then(Value::as_str).unwrap_or(""),
                jstr(&got, "verdict"), rev(0), rev(1)
            );
        }
        return 0;
    }
    let recs = fire_census(cfg, now - hours.unwrap_or(24.0) * 3600.0, now - FIRES_SETTLE_S, None, now, None);
    if as_json {
        let _ = writeln!(out, "{}", dumps_value(&Value::Array(recs), Some(1), false));
    } else {
        let complete = recs.iter().filter(|r| jbool(r, "complete")).count();
        let _ = writeln!(out, "{FIRES_V}: {} intervals, {complete} complete as read (none sealed); the denominator is every jit and reflex fire on a ledger turn, a turn counted once across both logs", recs.len());
        for r in &recs { let _ = writeln!(out, "{}", fires_line(r)); }
    }
    0
}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-fires-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_inject_ledger_reads_a_line_at_a_time() {
        let d = dir();
        let cfg = Cfg::new(d.clone());
        let path = d.join("inject-ledger.jsonl");
        let n = tooth_ledger(&path, &line()).unwrap();
        let (got, held) = peak(|| read_fire_ledger(&cfg, &path));
        assert_eq!((got.rows.len(), got.malformed.len(), got.state.as_str()), (0, n, "ok"));
        assert!(held < TOOTH_PEAK_MAX, "read_fire_ledger held {held} bytes over a 64 MiB ledger");
        let (got, held) = peak(|| read_scores(&path));
        assert_eq!((got.turns.len(), got.malformed.len()), (0, n));
        assert!(held < TOOTH_PEAK_MAX, "read_scores held {held} bytes over a 64 MiB ledger");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn interval_ends_is_bounded_and_safe_on_extreme_inputs() {
        assert!(interval_ends(f64::NAN, 100.0).0.is_empty());
        assert!(interval_ends(100.0, f64::INFINITY).0.is_empty());
        assert!(interval_ends(f64::NEG_INFINITY, 100.0).0.is_empty());
        assert!(interval_ends(200.0, 100.0).0.is_empty());
        assert!(interval_ends(0.0, 1e18).0.len() <= MAX_INTERVAL_ENDS);
        let (normal, step) = interval_ends(1_796_500_000.0, 1_796_510_800.0);
        assert_eq!(step, 3600);
        assert_eq!(normal.len(), 3);
    }
}
