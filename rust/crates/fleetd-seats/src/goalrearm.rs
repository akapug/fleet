//! When a harness `/goal` is cleared by an API auth error (`goal_status` `met:true` followed by
//! `"Goal cleared after an unrecoverable error..."`), and the seat is idle past `seats.goal_rearm_idle_s`,
//! types `/goal <condition>` back into the seat's pane for each `(seat, session, clear_at)` latch in
//! `<global>/.state/goal-rearm.json`. A send is no goal: it is done only when the transcript shows a `goal_status` newer
//! than the send, looked for on a later run. Without one it is typed once more, then the seat's lead is told that it did
//! not take. One keyed DM row (`goal-rearm`) to the lead says how it ended.

use crate::foldresume::Stamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const SENDER: &str = "goal-rearm";
pub const RECORD: &str = "goal-rearm.json";
const CLEAR_PREFIX: &str = "Goal cleared after an unrecoverable error";
/// Git's racy-clean window (2 s): a stat younger than this is never trusted for caching.
const RACY_WINDOW_NS: i64 = 2_000_000_000;
const MAX_SEEN_ENTRIES: usize = 2048;
const MAX_DONE_ENTRIES: usize = 4096;
const MAX_TRANSCRIPT_ENTRIES: usize = 2048;
/// Sends of one goal before the lead is told it did not take.
const MAX_SENDS: u64 = 2;
/// The most transcript bytes read for the goal a send should have set.
const MAX_SINCE_BYTES: u64 = 32 << 20;

/// Bounded, racy-clean cache of positive `(config_home, session) -> transcript path` lookups.
///
/// Reuses the settled `Stamp` of `<home>/projects` plus a single `symlink_metadata` regular-file check on the
/// cached path so unchanged seats avoid re-walking hundreds of `<home>/projects/*` subdirs every pass. Negative
/// (`None`) lookups are never cached so a newly-created transcript in an existing project subdir is seen at once.
#[derive(Debug, Default)]
pub struct TranscriptCache {
    entries: BTreeMap<(String, String), (Stamp, PathBuf)>,
    touched: BTreeSet<(String, String)>,
}

impl TranscriptCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resolve(&mut self, home: &str, session: &str) -> Option<PathBuf> {
        let key = (home.to_owned(), session.to_owned());
        self.touched.insert(key.clone());
        let projects_dir = Path::new(home).join("projects");
        let Ok(dir_meta) = std::fs::metadata(&projects_dir) else {
            self.entries.remove(&key);
            return None;
        };
        let dir_stamp = Stamp::of(&dir_meta);
        let settled = dir_stamp.settled(crate::foldresume::now_ns(), RACY_WINDOW_NS);
        if settled {
            if let Some((cached_dir_stamp, cached_path)) = self.entries.get(&key) {
                if *cached_dir_stamp == dir_stamp
                    && std::fs::symlink_metadata(cached_path).is_ok_and(|m| m.file_type().is_file())
                {
                    return Some(cached_path.clone());
                }
            }
        }
        let found = crate::facts::newest_transcript(home, session);
        match found {
            Some(path) => {
                let still_settled = settled
                    && std::fs::metadata(&projects_dir).is_ok_and(|after| Stamp::of(&after) == dir_stamp);
                if still_settled {
                    if self.entries.len() >= MAX_TRANSCRIPT_ENTRIES && !self.entries.contains_key(&key) {
                        if let Some(first) = self.entries.keys().next().cloned() {
                            self.entries.remove(&first);
                        }
                    }
                    self.entries.insert(key, (dir_stamp, path.clone()));
                } else {
                    self.entries.remove(&key);
                }
                Some(path)
            }
            None => {
                self.entries.remove(&key);
                None
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn begin_pass(&mut self) {
        self.touched.clear();
    }

    fn end_pass(&mut self) {
        self.entries.retain(|k, _| self.touched.contains(k));
        self.touched.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearedGoal {
    pub at: String,
    pub condition: String,
    pub ordinary: bool,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub max_age_h: f64,
    pub idle_s: f64,
    pub tail_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self { max_age_h: 24.0, idle_s: 30.0, tail_bytes: 262_144 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunReport {
    pub seats: usize,
    pub cleared: Vec<String>,
    pub rearmed: Vec<String>,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub session: String,
    pub transcript: Option<PathBuf>,
}

pub trait Seams {
    fn seats(&self) -> Vec<(String, Value)>;
    fn resting(&self, seat: &str, record: &Value) -> bool;
    fn binding(&self, seat: &str, record: &Value) -> Result<Binding, String>;
    /// Cached binding lookup used by [`Watch::run`]; defaults to [`Seams::binding`].
    fn binding_cached(&self, seat: &str, record: &Value, _cache: &mut TranscriptCache) -> Result<Binding, String> {
        self.binding(seat, record)
    }
    fn idle(&self, seat: &str, session: &str, now: f64) -> (Option<String>, Option<f64>);
    /// How many helpers of the seat run now ([`crate::duty::SeatsDuty::helpers_running`]); None is UNKNOWN.
    fn helpers(&self, seat: &str, record: &Value) -> Option<usize>;
    fn type_goal(&self, seat: &str, record: &Value, line: &str) -> Result<(), String>;
    fn lead(&self, seat: &str, record: &Value) -> String;
    fn post(&self, text: &str, dm: &str, key: &str) -> Result<(), String>;
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn sanitize_condition(condition: &str) -> Option<String> {
    let clean: String = condition.chars().filter(|&c| (c as u32) >= 32 && (c as u32) != 127).collect();
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub fn cleared_goal(lines: &[&str]) -> Option<ClearedGoal> {
    let mut goal: Option<(String, String)> = None;
    let mut met: Option<(String, String)> = None;
    let mut cleared: Option<ClearedGoal> = None;
    for line in lines {
        if !line.contains("\"goal_status\"") && !line.contains(CLEAR_PREFIX) {
            continue;
        }
        let Ok(Value::Object(rec)) = serde_json::from_str::<Value>(line) else { continue };
        if rec.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let ts = rec.get("timestamp").and_then(Value::as_str).unwrap_or("").to_owned();
        if rec.get("type").and_then(Value::as_str) == Some("system")
            && rec.get("subtype").and_then(Value::as_str) == Some("informational")
            && rec.get("content").and_then(Value::as_str).is_some_and(|c| c.starts_with(CLEAR_PREFIX))
        {
            cleared = Some(ClearedGoal {
                at: ts,
                condition: met.as_ref().map(|(c, _)| c.clone()).unwrap_or_default(),
                ordinary: false,
            });
            continue;
        }
        let Some(att) = rec.get("attachment").and_then(Value::as_object) else { continue };
        if att.get("type").and_then(Value::as_str) != Some("goal_status") {
            continue;
        }
        let cond = collapse_ws(att.get("condition").and_then(Value::as_str).unwrap_or(""));
        if att.get("met").and_then(Value::as_bool) == Some(true) {
            met = Some((cond, ts));
            goal = None;
            cleared = None;
        } else if !cond.is_empty() {
            goal = Some((cond, ts));
            met = None;
            cleared = None;
        }
    }
    if goal.is_some() {
        return None;
    }
    if cleared.is_some() {
        return cleared;
    }
    met.map(|(condition, at)| ClearedGoal { at, condition, ordinary: true })
}

pub fn row_text(seat: &str, cleared: &ClearedGoal, typed: bool, why: &str, helpers: Option<usize>) -> String {
    let cond: String = cleared.condition.chars().take(200).collect();
    if typed {
        format!(
            "[fleet goal-rearm] {seat}'s harness /goal was cleared at {} by an API auth error \
             (\"Goal cleared after an unrecoverable error (authentication failed)\"); its turn ended \
             and it was idle, so fleet typed the goal back into its pane and its session shows it set: {cond}",
            cleared.at
        )
    } else {
        let by_hand = if helpers == Some(0) {
            format!("`fleet seat relaunch {seat}` (a resumed seat re-reads its session), or type `/goal {cond}` into its pane.")
        } else {
            format!("type `/goal {cond}` into its pane, and {}.", fleetd_bones::seat_passes::keep_up(helpers))
        };
        format!(
            "[fleet goal-rearm] {seat}'s harness /goal was cleared at {} by an API auth error and \
             the seat is idle, but the goal could not be typed back: {why}. Re-arm it by hand: {by_hand}",
            cleared.at
        )
    }
}

fn read_tail_lines(path: &Path, tail_bytes: usize) -> Result<Vec<String>, String> {
    let (buf, truncated) = fleetd_infra::transcript::tail(path, tail_bytes.max(1024) as u64)
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if truncated && !lines.is_empty() {
        lines.remove(0);
    }
    Ok(lines)
}

/// Whether the transcript shows a goal set at `sent_at` or later, reading at least what was written past `from` bytes.
fn goal_set_since(path: &Path, from: u64, sent_at: f64, tail_bytes: usize) -> Result<bool, String> {
    let written = std::fs::metadata(path).map_err(|e| e.to_string())?.len().saturating_sub(from);
    let lines = read_tail_lines(path, written.clamp(tail_bytes as u64, MAX_SINCE_BYTES.max(tail_bytes as u64)) as usize)?;
    Ok(lines.iter().filter(|line| line.contains("\"goal_status\"")).any(|line| {
        let Ok(rec) = serde_json::from_str::<Value>(line) else { return false };
        rec.get("isSidechain").and_then(Value::as_bool) != Some(true)
            && rec.pointer("/attachment/type").and_then(Value::as_str) == Some("goal_status")
            // The send's own clock is read just before it; a second of slack for the two clocks' rounding.
            && rec.get("timestamp").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).is_some_and(|t| t.as_unix_f64() >= sent_at - 1.0)
    }))
}

const MAX_LATCH_BYTES: u64 = 1 << 20;

fn read_latch(state_dir: &Path) -> Result<Map<String, Value>, String> {
    let path = state_dir.join(RECORD);
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(&path, MAX_LATCH_BYTES, false) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match serde_json::from_slice::<Value>(&bytes).map_err(|e| format!("{}: {e}", path.display()))? {
        Value::Object(m) => Ok(m),
        _ => Err(format!("{}: latch must be a JSON object", path.display())),
    }
}

// writes: fleet's own
fn write_latch(state_dir: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    let _ = fleetd_infra::fs::create_private_dirs(state_dir);
    let path = state_dir.join(RECORD);
    let bytes = serde_json::to_vec_pretty(&Value::Object(doc.clone())).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| e.to_string())
}

type SeenEntry = (PathBuf, Stamp, usize, Option<ClearedGoal>);

pub struct Watch {
    state_dir: PathBuf,
    seen: BTreeMap<String, SeenEntry>,
    done: BTreeSet<(String, String, String)>,
    transcripts: TranscriptCache,
}

impl Watch {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            seen: BTreeMap::new(),
            done: BTreeSet::new(),
            transcripts: TranscriptCache::new(),
        }
    }

    fn cleared_of(&mut self, seat: &str, bound: &Binding, tail_bytes: usize) -> Result<Option<ClearedGoal>, String> {
        let Some(path) = bound.transcript.as_ref() else {
            self.seen.remove(seat);
            return Ok(None);
        };
        let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !meta.file_type().is_file() {
            self.seen.remove(seat);
            return Err(format!("{}: not a regular file", path.display()));
        }
        let stamp = Stamp::of(&meta);
        let settled = stamp.settled(crate::foldresume::now_ns(), RACY_WINDOW_NS);
        if settled {
            if let Some((prev_path, prev_stamp, prev_tail, prev)) = self.seen.get(seat) {
                if prev_path == path && *prev_stamp == stamp && *prev_tail == tail_bytes {
                    return Ok(prev.clone());
                }
            }
        }
        let owned = read_tail_lines(path, tail_bytes)?;
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let got = cleared_goal(&refs);
        let still_settled = settled
            && std::fs::symlink_metadata(path).is_ok_and(|after| after.file_type().is_file() && Stamp::of(&after) == stamp);
        if still_settled {
            if self.seen.len() >= MAX_SEEN_ENTRIES && !self.seen.contains_key(seat) {
                if let Some(first) = self.seen.keys().next().cloned() {
                    self.seen.remove(&first);
                }
            }
            self.seen.insert(seat.to_owned(), (path.clone(), stamp, tail_bytes, got.clone()));
        } else {
            self.seen.remove(seat);
        }
        Ok(got)
    }

    /// The sends of `seat`'s latch that no look has seen take yet: seen now, sent once more, or told as not taken.
    #[allow(clippy::too_many_arguments)]
    fn verify(&mut self, cfg: &Config, now: f64, seams: &dyn Seams, seat: &str, record: &Value, bound: &Binding, latch: &mut Map<String, Value>, report: &mut RunReport) {
        let pending: Vec<(String, Value)> = latch.get("typed").and_then(Value::as_object).into_iter().flatten()
            .filter(|(_, sent)| sent.get("pending").and_then(Value::as_bool) == Some(true))
            .map(|(key, sent)| (key.clone(), sent.clone()))
            .collect();
        for (key, mut sent) in pending {
            let Ok((of_seat, session, clear_at)) = serde_json::from_str::<(String, String, String)>(&key) else { continue };
            if of_seat != seat {
                continue;
            }
            let at = sent.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            let line = sent.get("line").and_then(Value::as_str).unwrap_or("").to_owned();
            let cleared = ClearedGoal { at: clear_at.clone(), condition: line.strip_prefix("/goal ").unwrap_or(&line).to_owned(), ordinary: false };
            let sends = sent.get("sends").and_then(Value::as_u64).unwrap_or(1);
            // The row to post, and the key that says it once.
            let mut told: Option<(String, &str)> = None;
            let Some(path) = bound.transcript.as_deref() else { continue };
            let seen = if session == bound.session {
                match goal_set_since(path, sent.get("from").and_then(Value::as_u64).unwrap_or(0), at, cfg.tail_bytes) {
                    Ok(seen) => seen,
                    Err(why) => {
                        report.failed.push(format!("{seat}: {why}"));
                        continue;
                    }
                }
            } else {
                false
            };
            if seen {
                sent["pending"] = json!(false);
                sent["seen"] = json!(now);
                told = Some((row_text(seat, &cleared, true, "", Some(0)), ""));
                report.rearmed.push(seat.to_owned());
            } else if now - at > cfg.max_age_h.max(0.0) * 3600.0 || session != bound.session {
                sent["pending"] = json!(false);
            } else {
                // A busy pane may hold the line queued: no verdict and no second send before it rests.
                let (state, ended) = seams.idle(seat, &bound.session, now);
                if state.as_deref() != Some("IDLE") || now - at < cfg.idle_s || ended.is_some_and(|e| !e.is_finite() || now - e < cfg.idle_s) {
                    continue;
                }
                let why = if sends < MAX_SENDS {
                    let from = std::fs::metadata(path).map_or(0, |m| m.len());
                    match seams.type_goal(seat, record, &line) {
                        Ok(()) => {
                            (sent["at"], sent["from"], sent["sends"]) = (json!(now), json!(from), json!(sends + 1));
                            None
                        }
                        Err(why) => Some(format!("it did NOT take: typed once, the session showed no new goal, and the second try failed ({why})")),
                    }
                } else {
                    Some(format!("it did NOT take: typed {sends} times, and the session shows no new goal"))
                };
                if let Some(why) = why {
                    sent["pending"] = json!(false);
                    report.failed.push(format!("{seat}: goal {why}"));
                    told = Some((row_text(seat, &cleared, false, &why, seams.helpers(seat, record)), "|failed"));
                }
            }
            if let Some(m) = latch.get_mut("typed").and_then(Value::as_object_mut) {
                m.insert(key, sent);
            }
            if let Err(why) = write_latch(&self.state_dir, latch) {
                report.failed.push(format!("{seat}: latch write failed: {why}"));
            }
            if let Some((text, suffix)) = told {
                if let Err(why) = seams.post(&text, &seams.lead(seat, record), &format!("goal-rearm|{seat}|{clear_at}{suffix}")) {
                    report.failed.push(format!("{seat}: post {why}"));
                }
            }
        }
    }

    pub fn run(&mut self, cfg: &Config, now: f64, seams: &dyn Seams) -> RunReport {
        let mut report = RunReport::default();
        if !now.is_finite() || !cfg.max_age_h.is_finite() || !cfg.idle_s.is_finite() {
            report.failed.push("goal-rearm: non-finite clock or config bound".to_owned());
            return report;
        }
        let mut latch = match read_latch(&self.state_dir) {
            Ok(doc) => doc,
            Err(why) => {
                report.failed.push(format!("latch: {why}"));
                return report;
            }
        };
        self.transcripts.begin_pass();
        let mut active_seats: BTreeSet<String> = BTreeSet::new();
        let max_age = cfg.max_age_h.max(0.0) * 3600.0;
        for (seat, record) in seams.seats() {
            if record.get("error").is_some()
                || record.get("config_home").and_then(Value::as_str).is_none_or(str::is_empty)
            {
                continue;
            }
            report.seats += 1;
            if seams.resting(&seat, &record) {
                continue;
            }
            active_seats.insert(seat.clone());
            let Ok(bound) = seams.binding_cached(&seat, &record, &mut self.transcripts) else { continue };
            self.verify(cfg, now, seams, &seat, &record, &bound, &mut latch, &mut report);
            // A goal cleared within the age bound is a row written within it, so an older file holds none to read. Most are
            // packed: each new front decoded them all to find nothing.
            let written = bound.transcript.as_deref().and_then(|p| std::fs::symlink_metadata(p).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok());
            if written.is_some_and(|at| now - at.as_secs_f64() > max_age) {
                continue;
            }
            let cleared = match self.cleared_of(&seat, &bound, cfg.tail_bytes) {
                Ok(c) => c,
                Err(why) => {
                    report.failed.push(format!("{seat}: {why}"));
                    continue;
                }
            };
            let Some(cleared) = cleared else { continue };
            if cleared.ordinary || cleared.condition.is_empty() {
                continue;
            }
            let Some(at_epoch) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(&cleared.at).map(|t| t.as_unix_f64()) else { continue };
            if now - at_epoch > max_age {
                continue;
            }
            report.cleared.push(seat.clone());
            let key_tuple = (seat.clone(), bound.session.clone(), cleared.at.clone());
            let key_json = serde_json::to_string(&json!([&seat, &bound.session, &cleared.at])).unwrap_or_default();
            if latch.get("typed").and_then(Value::as_object).is_some_and(|m| m.contains_key(&key_json))
                || self.done.contains(&key_tuple)
            {
                continue;
            }
            let (state, ended) = seams.idle(&seat, &bound.session, now);
            if state.as_deref() != Some("IDLE") {
                continue;
            }
            if ended.is_some_and(|e| !e.is_finite() || now - e < cfg.idle_s) {
                continue;
            }
            let Some(clean) = sanitize_condition(&cleared.condition) else {
                report.failed.push(format!("{seat}: goal condition is empty after control-character sanitization"));
                continue;
            };
            let line = format!("/goal {clean}");
            let from = bound.transcript.as_deref().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len());
            if let Err(why) = seams.type_goal(&seat, &record, &line) {
                report.failed.push(format!("{seat}: {why}"));
                let already_told = latch.get("told").and_then(Value::as_object).is_some_and(|m| m.contains_key(&key_json));
                if !already_told {
                    let lead = seams.lead(&seat, &record);
                    let row_key = format!("goal-rearm|{seat}|{}|failed", cleared.at);
                    if let Err(e) = seams.post(&row_text(&seat, &cleared, false, &why, seams.helpers(&seat, &record)), &lead, &row_key) {
                        report.failed.push(format!("{seat}: post {e}"));
                    } else {
                        if let Some(m) = latch.entry("told").or_insert_with(|| json!({})).as_object_mut() {
                            m.insert(key_json, json!(now));
                        }
                        let _ = write_latch(&self.state_dir, &latch);
                    }
                }
                continue;
            }
            if let Some(m) = latch.entry("typed").or_insert_with(|| json!({})).as_object_mut() {
                m.insert(key_json, json!({"at": now, "line": line, "from": from, "sends": 1, "pending": true}));
            }
            if let Err(why) = write_latch(&self.state_dir, &latch) {
                report.failed.push(format!("{seat}: latch write failed: {why}"));
            }
            if self.done.len() >= MAX_DONE_ENTRIES {
                self.done.clear();
            }
            self.done.insert(key_tuple);
        }
        self.seen.retain(|seat, _| active_seats.contains(seat));
        self.transcripts.end_pass();
        report
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::cell::Cell;

    struct FakeSeams {
        transcript: PathBuf,
        ended: Option<f64>,
        typed: Cell<usize>,
    }

    impl Seams for FakeSeams {
        fn seats(&self) -> Vec<(String, Value)> {
            vec![("s1".into(), json!({"config_home": "/tmp"}))]
        }
        fn resting(&self, _seat: &str, _record: &Value) -> bool {
            false
        }
        fn binding(&self, _seat: &str, _record: &Value) -> Result<Binding, String> {
            Ok(Binding { session: "sess-1".into(), transcript: Some(self.transcript.clone()) })
        }
        fn idle(&self, _seat: &str, _session: &str, _now: f64) -> (Option<String>, Option<f64>) {
            (Some("IDLE".into()), self.ended)
        }
        fn helpers(&self, _seat: &str, _record: &Value) -> Option<usize> {
            Some(0)
        }
        fn type_goal(&self, _seat: &str, _record: &Value, _line: &str) -> Result<(), String> {
            self.typed.set(self.typed.get() + 1);
            Ok(())
        }
        fn lead(&self, _seat: &str, _record: &Value) -> String {
            "lead-1".into()
        }
        fn post(&self, _text: &str, _dm: &str, _key: &str) -> Result<(), String> {
            Ok(())
        }
    }

    // danger: refusal: a relaunch advised over running helpers cuts their work.
    #[test]
    fn a_goal_row_advises_no_relaunch_while_helpers_run() {
        let cleared = ClearedGoal { at: "t".into(), condition: "c".into(), ordinary: false };
        assert!(row_text("s1", &cleared, false, "w", Some(0)).contains("fleet seat relaunch s1"));
        let busy = row_text("s1", &cleared, false, "w", Some(2));
        assert!(!busy.contains("seat relaunch") && busy.contains("2 helper(s) of it run"), "{busy}");
        let unknown = row_text("s1", &cleared, false, "w", None);
        assert!(!unknown.contains("relaunch") && unknown.contains("unknown") && unknown.contains("ask it or look at its pane first"), "{unknown}");
    }

    #[test]
    fn read_latch_refuses_dangling_symlink_and_non_object_json() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-goalrearm-latch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let d1 = base.join("d1");
        let d2 = base.join("d2");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        std::os::unix::fs::symlink(d1.join("missing.json"), d1.join(RECORD)).unwrap();
        assert!(read_latch(&d1).is_err());
        std::fs::write(d2.join(RECORD), json!([1, 2]).to_string()).unwrap();
        assert!(read_latch(&d2).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn watch_run_fails_closed_on_non_finite_clocks_and_idle() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-goalrearm-nan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let tx = base.join("tx.jsonl");
        let l1 = json!({"timestamp": "2026-12-10T00:00:00Z", "attachment": {"type": "goal_status", "condition": "finish", "met": true}});
        let l2 = json!({"timestamp": "2026-12-10T00:00:01Z", "type": "system", "subtype": "informational", "content": "Goal cleared after an unrecoverable error (auth)"});
        std::fs::write(&tx, format!("{l1}\n{l2}\n")).unwrap();
        let seams_nan_idle = FakeSeams { transcript: tx.clone(), ended: Some(f64::NAN), typed: Cell::new(0) };
        let mut watch = Watch::new(base.join("state1"));
        watch.run(&Config::default(), 1_796_860_810.0, &seams_nan_idle);
        assert_eq!(seams_nan_idle.typed.get(), 0, "NaN idle timestamp must not bypass idle wait");
        let seams_nan_now = FakeSeams { transcript: tx, ended: Some(0.0), typed: Cell::new(0) };
        let mut watch2 = Watch::new(base.join("state2"));
        let report = watch2.run(&Config::default(), f64::NAN, &seams_nan_now);
        assert_eq!(seams_nan_now.typed.get(), 0, "NaN now must not rearm");
        assert!(!report.failed.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
