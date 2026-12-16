//! The mood projection and its obligations on the kernel's clock: gen3 fleetd/bones/mood.py (`kernel.subscribe(
//! "mood-obligations", "mood", due, fire)` at :469, the `mood` projection and the `mood-wake` remedy) over the seat mood
//! files gen3 fleetd/mood.py reads (`<global>/.state/seat-mood/<seat>.json`, its `.measured` reading, and the history
//! `seat-mood.jsonl` with its `.1` roll).
//!
//! The owner's rule (task/11854): seat mood feedback reaches the lead by sensor, with nobody having to remember to run
//! `fleet seat mood`, so pain turns into cures by itself.
//!
//!   (2a) when `mood.obligation_seats` seats name the same pain inside `mood.fresh_s`, one obligation `mood-pain/<slug>`
//!        lands on the lead naming the pain, the seats, and whether an owned row already exists; it clears when one does
//!        or fewer seats name it;
//!   (2b) when any seat rates `mood.obligation_low_rating` or under, `mood-low/<seat>`, the same way;
//!   (3)  when the cure for a named pain is in the live release, the seats that named it are asked once to check in again.
//!
//! The lead is `mood.lead_seat`, else `tasks.trunk_keeper.escalation_seat`. `alive.mood` off fires nothing (no
//! obligation, no wake, no re-ask); the projection stays mounted so turning it back on fires on what stands. The projection
//! folds when a mood file moves and every `bones.poll_s`; the subscription runs when the projection's result moves and fires
//! only when its key (the pains past the bar, the low ratings, the cures, the switch) is new.
//!
//! NOT BOUND IN GEN5 YET, and said by `fleet q mood`: part (3) reads the live release from gen3's `lands` projection,
//! which no gen5 duty hands this kernel, so no cure re-ask is sent; and an owned row is found in the task union (duty 8's
//! fold, the `Rows` seam), read when the pass fires and when an obligation settles.

use crate::bodies::{num, on, text, words, Seams, Setting};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::{Bones, Opener};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const SUB: &str = "timer:kernel:sub:mood-obligations";
/// The projection the subscription reads.
pub const PROJECTION: &str = "q:mood";
pub const PREFIX_PAIN: &str = "mood-pain/";
pub const PREFIX_LOW: &str = "mood-low/";
pub const REMEDY: &str = "mood-wake";
const MEASURED: &str = ".measured";
const LINE_MAX: usize = 200;
/// level -> its word (gen3 `mood.LEVELS`; the faces are the console's drawing).
pub const LEVELS: [(i64, &str); 5] = [(5, "happy"), (4, "content"), (3, "so-so"), (2, "unhappy"), (1, "very unhappy")];

// -- the seat mood files (gen3 fleetd/mood.py) ------------------------------------------------------------------------------

fn word_ok(w: &str) -> bool {
    let b = w.as_bytes();
    (1..=24).contains(&b.len()) && b[0].is_ascii_lowercase() && b.iter().all(|c| c.is_ascii_lowercase() || *c == b'-')
}

fn seat_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(c))
}

fn lane_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(c))
}

/// gen3 `_one_line`: no control, format or line/paragraph separator character.
fn one_line(text: &str) -> bool {
    !text.chars().any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{ad}'))
}

fn seat_file(state_dir: &Path, seat: &str) -> Option<PathBuf> {
    let key = seat.to_lowercase();
    seat_ok(&key).then(|| state_dir.join("seat-mood").join(format!("{key}.json")))
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = crate::wake::read::read_regular(path).ok()??;
    fleetd_infra::json::decode::<Value>(&bytes).ok()
}

/// One check-in as every reader reads it (gen3 `_reading`): {word, at, rating, why, blocker, win, lane}, or None.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub word: String,
    pub at: f64,
    pub rating: Option<i64>,
    pub why: Option<String>,
    pub blocker: Option<String>,
    pub win: Option<String>,
    pub lane: Option<String>,
}

const RACY_S: f64 = 2.0;
type FileStamp = (u64, u64, u64, u32, i128, i128);
type HistoryMap = BTreeMap<String, (Value, f64)>;

fn file_stat(path: &Path) -> Option<(FileStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now - changed >= RACY_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
}

fn parse_checkins_bytes(bytes: &[u8], out: &mut HistoryMap) {
    for raw in bytes.split_inclusive(|b| *b == b'\n').filter(|l| l.ends_with(b"\n")) {
        let Ok(row) = fleetd_infra::json::decode::<Value>(raw) else { continue };
        if row.get("kind").is_some_and(|k| !k.is_null() && k != false && k != "") {
            continue;
        }
        let Some(seat) = row.get("seat").and_then(Value::as_str) else { continue };
        let at = match row.get("ts") {
            Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64),
            _ => row.get("at").and_then(Value::as_f64),
        };
        if let Some(at) = at {
            out.insert(seat.to_lowercase(), (row, at));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryKey {
    Absent,
    Stamp(FileStamp),
    Uncached,
}

/// Stat-keyed, directory-pruned cache for one mounted `q:mood` projection: avoids re-reading and re-parsing
/// unchanged `seat-mood.jsonl.1`, `seat-mood.jsonl`, `seat-mood/*.json`, and `seat-mood/*.measured` files on
/// every single `.measured` dir-mtime bump or `bones.poll_s` tick.
#[derive(Default)]
struct MoodCache {
    rotated: Option<(FileStamp, HistoryMap)>,
    live: Option<(FileStamp, HistoryMap)>,
    merged: Option<(HistoryKey, HistoryKey, Arc<HistoryMap>)>,
    json_files: BTreeMap<String, (FileStamp, Option<Report>)>,
    measured_files: BTreeMap<String, (FileStamp, Option<(String, f64)>)>,
}

impl MoodCache {
    fn read_jsonl_slot(path: &Path, slot: &mut Option<(FileStamp, HistoryMap)>) -> (HistoryKey, Option<HistoryMap>) {
        let before = file_stat(path);
        if let Some((stamp, true)) = before {
            if slot.as_ref().is_some_and(|(s, _)| *s == stamp) {
                return (HistoryKey::Stamp(stamp), None);
            }
        }
        match crate::wake::read::read_regular(path) {
            Ok(Some(bytes)) => {
                let mut map = HistoryMap::new();
                parse_checkins_bytes(&bytes, &mut map);
                if let Some((stamp, true)) = before {
                    if file_stat(path).is_some_and(|(after, settled)| settled && after == stamp) {
                        *slot = Some((stamp, map));
                        return (HistoryKey::Stamp(stamp), None);
                    }
                }
                *slot = None;
                (HistoryKey::Uncached, Some(map))
            }
            Ok(None) => {
                *slot = None;
                (HistoryKey::Absent, Some(HistoryMap::new()))
            }
            Err(_) => {
                *slot = None;
                (HistoryKey::Uncached, Some(HistoryMap::new()))
            }
        }
    }

    fn checkins(&mut self, state_dir: &Path) -> Arc<HistoryMap> {
        let rot_path = state_dir.join("seat-mood.jsonl.1");
        let live_path = state_dir.join("seat-mood.jsonl");
        let (rot_key, rot_fresh) = Self::read_jsonl_slot(&rot_path, &mut self.rotated);
        let (live_key, live_fresh) = Self::read_jsonl_slot(&live_path, &mut self.live);
        let cacheable = rot_key != HistoryKey::Uncached && live_key != HistoryKey::Uncached;
        if cacheable {
            if let Some((mrk, mlk, merged)) = &self.merged {
                if *mrk == rot_key && *mlk == live_key {
                    return Arc::clone(merged);
                }
            }
        }
        let mut out = match (&rot_fresh, &self.rotated) {
            (Some(fresh), _) => fresh.clone(),
            (None, Some((_, cached))) => cached.clone(),
            (None, None) => HistoryMap::new(),
        };
        let live_src = match (&live_fresh, &self.live) {
            (Some(fresh), _) => Some(fresh),
            (None, Some((_, cached))) => Some(cached),
            (None, None) => None,
        };
        if let Some(live_map) = live_src {
            for (k, v) in live_map {
                out.insert(k.clone(), v.clone());
            }
        }
        let arc = Arc::new(out);
        if cacheable {
            self.merged = Some((rot_key, live_key, Arc::clone(&arc)));
        } else {
            self.merged = None;
        }
        arc
    }

    fn own_report(
        &mut self,
        mdir: &Path,
        listed: &BTreeSet<&str>,
        seat: &str,
        pass: &mut BTreeMap<String, Option<Report>>,
    ) -> Option<Report> {
        let key = seat.to_lowercase();
        if !seat_ok(&key) {
            return None;
        }
        let fname = format!("{key}.json");
        if let Some(hit) = pass.get(&fname) {
            return hit.clone();
        }
        if !listed.contains(fname.as_str()) {
            self.json_files.remove(&fname);
            pass.insert(fname, None);
            return None;
        }
        let path = mdir.join(&fname);
        let before = file_stat(&path);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_report)) = self.json_files.get(&fname) {
                if *cached_stamp == stamp {
                    let res = cached_report.clone();
                    pass.insert(fname, res.clone());
                    return res;
                }
            }
        }
        let parsed = read_json(&path).and_then(|g| {
            let at = g.get("at").and_then(Value::as_f64);
            reading(&g, at, None)
        });
        if let Some((stamp, true)) = before {
            if file_stat(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                self.json_files.insert(fname.clone(), (stamp, parsed.clone()));
            } else {
                self.json_files.remove(&fname);
            }
        } else {
            self.json_files.remove(&fname);
        }
        pass.insert(fname, parsed.clone());
        parsed
    }

    fn raw_measured(
        &mut self,
        mdir: &Path,
        listed: &BTreeSet<&str>,
        seat: &str,
        pass: &mut BTreeMap<String, Option<(String, f64)>>,
    ) -> Option<(String, f64)> {
        let key = seat.to_lowercase();
        if !seat_ok(&key) {
            return None;
        }
        let fname = format!("{key}{MEASURED}");
        if let Some(hit) = pass.get(&fname) {
            return hit.clone();
        }
        if !listed.contains(fname.as_str()) {
            self.measured_files.remove(&fname);
            pass.insert(fname, None);
            return None;
        }
        let path = mdir.join(&fname);
        let before = file_stat(&path);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_val)) = self.measured_files.get(&fname) {
                if *cached_stamp == stamp {
                    let res = cached_val.clone();
                    pass.insert(fname, res.clone());
                    return res;
                }
            }
        }
        let parsed = read_json(&path).and_then(|got| {
            let state = got.get("state")?.as_str()?.to_owned();
            let at = got.get("at").filter(|v| v.is_number())?.as_f64()?;
            Some((state, at))
        });
        if let Some((stamp, true)) = before {
            if file_stat(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                self.measured_files.insert(fname.clone(), (stamp, parsed.clone()));
            } else {
                self.measured_files.remove(&fname);
            }
        } else {
            self.measured_files.remove(&fname);
        }
        pass.insert(fname, parsed.clone());
        parsed
    }
}

fn combine_latest(own: Option<Report>, seat: &str, history: &HistoryMap) -> Option<Report> {
    if let Some((row, at)) = history.get(&seat.to_lowercase()) {
        let lane = row.get("lane").and_then(Value::as_str).filter(|l| lane_ok(l));
        if let Some(lane) = lane {
            if own.as_ref().is_none_or(|o| *at >= o.at.trunc()) {
                return reading(row, Some(*at), Some(lane.to_owned())).or(own);
            }
        }
    }
    own
}

fn reading(got: &Value, at: Option<f64>, lane: Option<String>) -> Option<Report> {
    let word = got.get("word")?.as_str().filter(|w| word_ok(w))?;
    let at = at?;
    let txt = |k: &str| got.get(k).and_then(Value::as_str).filter(|v| !v.is_empty() && one_line(v)).map(|v| v.chars().take(LINE_MAX).collect());
    let rating = got.get("rating").and_then(Value::as_i64).filter(|r| (1..=5).contains(r) && !got["rating"].is_boolean());
    Some(Report { word: word.into(), at, rating, why: txt("why"), blocker: txt("blocker"), win: txt("win"), lane })
}

/// {seat key: (its last check-in row, its time)} over the history, the rolled `.1` behind the live file (gen3 `checkins`).
pub fn checkins(state_dir: &Path) -> BTreeMap<String, (Value, f64)> {
    let mut out = BTreeMap::new();
    let path = state_dir.join("seat-mood.jsonl");
    for file in [state_dir.join("seat-mood.jsonl.1"), path] {
        let Ok(Some(bytes)) = crate::wake::read::read_regular(&file) else { continue };
        parse_checkins_bytes(&bytes, &mut out);
    }
    out
}

/// What the seat last said, its lane's check-in included when it is the newest (gen3 `latest`).
pub fn latest(state_dir: &Path, seat: &str, history: &BTreeMap<String, (Value, f64)>) -> Option<Report> {
    let path = seat_file(state_dir, seat)?;
    let own = read_json(&path).and_then(|g| { let at = g.get("at").and_then(Value::as_f64); reading(&g, at, None) });
    combine_latest(own, seat, history)
}

fn level(report: Option<&Report>, happy: &BTreeSet<String>, unhappy: &BTreeSet<String>) -> Option<i64> {
    let r = report?;
    Some(r.rating.unwrap_or(if happy.contains(&r.word) { 4 } else if unhappy.contains(&r.word) { 2 } else { 3 }))
}

/// {state: level} from `mood.measured_levels` words `state=1..5`.
pub fn measured_levels(words: &[String]) -> BTreeMap<String, i64> {
    words.iter().filter_map(|w| {
        let (state, value) = w.split_once('=')?;
        let lvl: i64 = value.trim().parse().ok().filter(|l| (1..=5).contains(l) && value.trim().bytes().all(|b| b.is_ascii_digit()))?;
        Some((state.trim().to_owned(), lvl))
    }).collect()
}

/// The pain slugs one text names, lower case, each once (gen3 `pains_of`: `(?<![a-z0-9])pain:([a-z0-9][a-z0-9-]{1,47})\b`).
pub fn pains_of(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let b = lower.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut out = BTreeSet::new();
    let mut i = 0;
    while let Some(off) = lower[i..].find("pain:") {
        let at = i + off;
        i = at + 5;
        if at > 0 && b[at - 1].is_ascii_alphanumeric() {
            continue;
        }
        let start = at + 5;
        let mut end = start;
        while end < b.len() && end - start < 48 && (b[end].is_ascii_alphanumeric() || b[end] == b'-') {
            end += 1;
        }
        if end == start || !b[start].is_ascii_alphanumeric() {
            continue;
        }
        // Backtrack to a word boundary, as the regex's greedy run does, keeping at least two characters.
        while end - start >= 2 {
            let before = word(b[end - 1]);
            let after = end < b.len() && word(b[end]);
            if before != after {
                break;
            }
            end -= 1;
        }
        if end - start >= 2 {
            out.insert(lower[start..end].to_owned());
        }
    }
    out.into_iter().collect()
}

/// The text a check-in's explicit `pain:<slug>` tags are read from: its blocker, why and win.
pub fn pain_text(r: &Report) -> String {
    [&r.blocker, &r.why, &r.win].iter().map(|v| v.as_deref().unwrap_or("")).collect::<Vec<_>>().join(" ")
}

/// gen3 bones/mood.py `extract_pains`: explicit tags anywhere, and a known pain's bare word in the blocker, or in the why
/// under a so-so or worse (a why under a win is the seat saying the pain is GONE).
pub fn extract_pains(r: &Report, known: &[String]) -> Vec<String> {
    let mut slugs: BTreeSet<String> = pains_of(&pain_text(r)).into_iter().collect();
    let fields = if r.rating.is_some_and(|x| x >= 4) { vec![&r.blocker] } else { vec![&r.blocker, &r.why] };
    let lower = fields.iter().map(|v| v.as_deref().unwrap_or("")).collect::<Vec<_>>().join(" ").to_lowercase();
    for kp in known {
        let slug = kp.trim().to_lowercase();
        if slug.is_empty() {
            continue;
        }
        let bounded = lower.match_indices(&slug).any(|(at, _)| {
            let pre = lower[..at].chars().next_back().is_none_or(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()));
            let post = lower[at + slug.len()..].chars().next().is_none_or(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()));
            pre && post
        });
        if bounded || (slug == "replay" && lower.contains("replay"))
            || (slug == "release-moves" && (lower.contains("release move") || lower.contains("release-move"))) {
            slugs.insert(slug);
        }
    }
    slugs.into_iter().collect()
}

// -- the projection's state (gen3 bones/mood.py init/refresh) ---------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Low {
    pub seat: String,
    pub rating: i64,
    pub blocker: Option<String>,
    pub why: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LiveRow {
    pub seat: String,
    pub checkin_at: Option<f64>,
    pub word: Option<String>,
    pub measured_at: f64,
    pub state: String,
    pub stale: bool,
}

#[derive(Clone, Debug, Default)]
pub struct MoodState {
    pub counts: BTreeMap<i64, i64>,
    pub pain_seats: BTreeMap<String, Vec<String>>,
    pub low_ratings: Vec<Low>,
    pub top_pain: Option<(String, usize)>,
    pub live: Vec<LiveRow>,
    pub stale_s: f64,
}

/// Fold the check-ins and measured readings (gen3 `refresh`, `rollup`, `live_rows`).
pub fn refresh(global: &Path, s: &Setting, now: f64) -> MoodState {
    let mut cache = MoodCache::default();
    refresh_with_cache(global, s, now, &mut cache)
}

fn refresh_with_cache(global: &Path, s: &Setting, now: f64, cache: &mut MoodCache) -> MoodState {
    let state_dir = global.join(".state");
    let fresh_s = num(s, "mood.fresh_s", 86_400.0);
    let low_bar = num(s, "mood.obligation_low_rating", 2.0) as i64;
    let known = words(s, "mood.known_pains");
    let happy: BTreeSet<String> = words(s, "mood.happy_words").into_iter().collect();
    let unhappy: BTreeSet<String> = words(s, "mood.unhappy_words").into_iter().collect();
    let levels = measured_levels(&words(s, "mood.measured_levels"));
    let mdir = state_dir.join("seat-mood");
    let listed: Vec<String> = std::fs::read_dir(&mdir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned)).collect();
    let listed_set: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
    cache.json_files.retain(|k, _| listed_set.contains(k.as_str()));
    cache.measured_files.retain(|k, _| listed_set.contains(k.as_str()));
    let history = cache.checkins(&state_dir);
    let mut pass_json = BTreeMap::new();
    let mut pass_measured = BTreeMap::new();
    let mut seats: Vec<String> = listed.iter().filter_map(|n| n.strip_suffix(".json")).map(str::to_owned).collect();
    let own: BTreeSet<String> = seats.iter().cloned().collect();
    let laned: BTreeSet<String> = history.iter().filter(|(_, (row, _))| row.get("lane").is_some_and(|l| !l.is_null() && l != "")).map(|(k, _)| k.clone()).collect();
    seats.extend(laned.difference(&own).cloned());
    let mut st = MoodState { counts: LEVELS.iter().map(|(l, _)| (*l, 0)).collect(), ..MoodState::default() };
    for seat in &seats {
        let own_report = cache.own_report(&mdir, &listed_set, seat, &mut pass_json);
        let report = combine_latest(own_report, seat, &history);
        let mut lvl = level(report.as_ref(), &happy, &unhappy);
        let mut stale = report.as_ref().is_some_and(|r| (now - r.at).max(0.0) > fresh_s);
        if report.is_none() || stale {
            let meas = cache.raw_measured(&mdir, &listed_set, seat, &mut pass_measured)
                .and_then(|(state, at)| levels.get(&state).map(|&mlvl| (state, mlvl, at)));
            if let Some((_, mlvl, at)) = meas.filter(|m| (now - m.2).max(0.0) <= fresh_s) {
                let _ = at;
                (lvl, stale) = (Some(mlvl), false);
            }
        }
        if let (Some(l), false) = (lvl, stale) {
            *st.counts.entry(l).or_insert(0) += 1;
        }
        let Some(r) = report.filter(|_| !stale) else { continue };
        for slug in extract_pains(&r, &known) {
            st.pain_seats.entry(slug).or_default().push(seat.clone());
        }
        if let Some(rating) = r.rating.filter(|x| *x <= low_bar) {
            st.low_ratings.push(Low { seat: seat.clone(), rating, blocker: r.blocker.clone(), why: r.why.clone() });
        }
    }
    let mut ranked: Vec<(&String, usize)> = st.pain_seats.iter().map(|(k, v)| (k, v.len())).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    st.top_pain = ranked.first().map(|(k, n)| ((*k).clone(), *n));
    st.stale_s = num(s, "mood.checkin_stale_s", 43_200.0);
    let measured_names: BTreeSet<String> = listed.iter().filter_map(|n| n.strip_suffix(MEASURED)).map(str::to_owned).collect();
    for seat in measured_names {
        let meas = cache.raw_measured(&mdir, &listed_set, &seat, &mut pass_measured)
            .and_then(|(state, at)| levels.get(&state).map(|&mlvl| (state, mlvl, at)));
        let Some((state, _, at)) = meas.filter(|m| now - m.2 <= st.stale_s) else { continue };
        let own_report = cache.own_report(&mdir, &listed_set, &seat, &mut pass_json);
        let report = combine_latest(own_report, &seat, &history);
        let checkin_at = report.as_ref().map(|r| r.at);
        st.live.push(LiveRow { seat, word: report.map(|r| r.word), measured_at: at, state,
                               stale: checkin_at.is_none_or(|c| now - c > st.stale_s), checkin_at });
    }
    st.live.sort_by(|a, b| (a.checkin_at.is_some(), a.checkin_at.unwrap_or(0.0)).partial_cmp(&(b.checkin_at.is_some(), b.checkin_at.unwrap_or(0.0)))
        .unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.seat.cmp(&b.seat)));
    st
}

fn ago(seconds: f64) -> String {
    fleetd_infra::time::ago_words(seconds)
}

/// `fleet q mood` (gen3 the projection's `query`).
pub fn lines(st: &MoodState, now: f64) -> Vec<String> {
    let counts = LEVELS.iter().map(|(l, w)| format!("{} {w}", st.counts.get(l).copied().unwrap_or(0))).collect::<Vec<_>>().join(", ");
    let mut out = vec![format!("mood: {counts}")];
    if let Some((slug, n)) = &st.top_pain {
        out.push(format!("  top pain: {slug} ({n} seat(s): {})", st.pain_seats.get(slug).map(|v| v.join(", ")).unwrap_or_default()));
    }
    if !st.low_ratings.is_empty() {
        let low = st.low_ratings.iter().map(|x| format!("@{} ({}/5)", x.seat, x.rating)).collect::<Vec<_>>().join(", ");
        out.push(format!("  low ratings ({}): {low}", st.low_ratings.len()));
    }
    let stale = st.live.iter().filter(|r| r.stale).count();
    out.push(format!("  check-ins: {stale} of {} live seats stale (older than {}, mood.checkin_stale_s)", st.live.len(), ago(st.stale_s)));
    let age = |at: Option<f64>| at.map_or_else(|| "never".into(), |a| format!("{} ago", ago(now - a)));
    for r in &st.live {
        out.push(format!("    {:<36} check-in {:<8} {:<12} measured {} {}{}", r.seat, age(r.checkin_at), r.word.as_deref().unwrap_or("-"),
                         r.state, age(Some(r.measured_at)), if r.stale { "  STALE" } else { "" }));
    }
    out.push("  cure re-ask: UNKNOWN, no live release reading is bound in fleet 0.1 yet".into());
    out
}

// -- the subscription ---------------------------------------------------------------------------------------------------------

const CLOSED: [&str; 5] = ["done", "closed", "abandoned", "archived", "cancelled"];

fn open_owned<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>) -> impl Iterator<Item = (&String, &Map<String, Value>)> {
    rows.iter().map(|(id, r)| (id, r.borrow())).filter(|(_, r)| {
        let state = r.get("state").or_else(|| r.get("status")).and_then(Value::as_str).unwrap_or("");
        !CLOSED.contains(&state) && r.get("owner").and_then(Value::as_str).is_some_and(|o| !o.is_empty())
    })
}

fn refs(r: &Map<String, Value>) -> Vec<String> {
    r.get("refs").and_then(Value::as_array).into_iter().flatten().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).collect()
}

fn title(r: &Map<String, Value>) -> String {
    r.get("title").and_then(Value::as_str).unwrap_or("").to_lowercase()
}

/// An open owned row addressing this pain (gen3 `find_owned_row_for_pain`): (id, owner).
pub fn owned_for_pain<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, slug: &str) -> Option<(String, String)> {
    open_owned(rows).find(|(_, r)| {
        let (refs, t) = (refs(r), title(r));
        refs.contains(&format!("friction-cause:pain|{slug}")) || refs.contains(&format!("mood:{slug}"))
            || t.contains(&format!("seat pain: {slug}")) || t.contains(&format!("pain:{slug}")) || t.contains(slug)
    }).map(|(id, r)| (id.clone(), r["owner"].as_str().unwrap_or("").to_owned()))
}

/// An open owned row addressing this seat's low rating (gen3 `find_owned_row_for_seat`).
pub fn owned_for_seat<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, seat: &str) -> Option<(String, String)> {
    open_owned(rows).find(|(_, r)| {
        let (refs, t) = (refs(r), title(r));
        r.get("owner").and_then(Value::as_str) == Some(seat) || refs.contains(&format!("seat:{seat}"))
            || refs.contains(&format!("mood:{seat}")) || t.contains(&seat.to_lowercase())
    }).map(|(id, r)| (id.clone(), r["owner"].as_str().unwrap_or("").to_owned()))
}

/// The seat mood obligations land on: `mood.lead_seat`, else `tasks.trunk_keeper.escalation_seat`.
pub fn lead_seat(s: &Setting) -> Option<String> {
    [text(s, "mood.lead_seat"), text(s, "tasks.trunk_keeper.escalation_seat")].into_iter().find(|t| !t.is_empty())
}

/// Duty 8's task union as the Rows seam hands it.
type Union = Arc<BTreeMap<String, Arc<Map<String, Value>>>>;

struct Shared {
    global: PathBuf,
    seams: Seams,
    state: Mutex<MoodState>,
    cache: Mutex<MoodCache>,
}

impl Shared {
    fn refresh(&self, now: f64) -> MoodState {
        let st = {
            let mut cache = hold(&self.cache);
            refresh_with_cache(&self.global, &self.seams.setting, now, &mut cache)
        };
        *hold(&self.state) = st.clone();
        st
    }

    fn rows(&self) -> Result<Union, String> {
        match &self.seams.rows {
            Some(rows) => rows(),
            None => Err("no task union is bound here".into()),
        }
    }

    fn owned_info(&self, found: Result<Option<(String, String)>, String>) -> String {
        match found {
            Ok(Some((id, owner))) => format!("owned row: {id} (@{owner})"),
            Ok(None) => "no owned row exists".into(),
            Err(why) => format!("whether an owned row exists is UNKNOWN ({why})"),
        }
    }
}

struct Sub {
    shared: Arc<Shared>,
    opener: Opener,
    last_key: Option<String>,
}

impl Sub {
    fn key(&self, st: &MoodState) -> String {
        let n = num(&self.shared.seams.setting, "mood.obligation_seats", 3.0) as usize;
        let pains: Vec<(String, usize)> = st.pain_seats.iter().filter(|(_, v)| v.len() >= n).map(|(k, v)| (k.clone(), v.len())).collect();
        let mut lows: Vec<(String, i64)> = st.low_ratings.iter().map(|l| (l.seat.clone(), l.rating)).collect();
        lows.sort();
        format!("{pains:?}|{lows:?}|[]|{}", on(&self.shared.seams.setting, "alive.mood"))
    }

    fn fire(&self, st: &MoodState, now: f64, at: std::time::SystemTime) -> Vec<String> {
        let s = &self.shared.seams.setting;
        let lead = lead_seat(s);
        let n = num(s, "mood.obligation_seats", 3.0) as usize;
        let mut failed = Vec::new();
        let rows = self.shared.rows();
        let mood_inputs = || vec![Input::File(self.shared.global.join(".state").join("seat-mood.jsonl")),
                                  Input::Dir(self.shared.global.join(".state").join("seat-mood"))];
        let deadline = at + Duration::from_secs(86_400);
        let tell = |text: String, key: String| {
            if let (Some(lead), Some(tell)) = (&lead, &self.shared.seams.tell) {
                let _ = tell(lead, &format!("[ACT] @{lead} seat mood: {text}"), &key);
            }
        };
        for (slug, seats) in st.pain_seats.iter().filter(|(_, v)| v.len() >= n) {
            let info = self.shared.owned_info(rows.as_ref().map(|r| owned_for_pain(r, slug)).map_err(Clone::clone));
            let mut sorted = seats.clone();
            sorted.sort();
            let why = format!("pain:{slug} named by {} seats ({}); {info}", seats.len(), sorted.join(", "));
            let (shared, slug_d) = (Arc::clone(&self.shared), slug.clone());
            let ob = Obligation {
                id: format!("{PREFIX_PAIN}{slug}"), owner: lead.clone().unwrap_or_else(|| "unowned".into()), deadline,
                remedy: REMEDY.into(), args: json!({"slug": slug, "seats": seats, "lead": lead}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: mood_inputs(),
                discharge: Box::new(move |t| {
                    if let Ok(Some((id, owner))) = shared.rows().map(|r| owned_for_pain(&r, &slug_d)) {
                        return Ok(Some(format!("owned row exists: {id} (@{owner})")));
                    }
                    let st = shared.refresh(crate::bodies::epoch(t));
                    let cur = st.pain_seats.get(&slug_d).map_or(0, Vec::len);
                    Ok((cur < n).then(|| format!("fewer than {n} seats name pain:{slug_d} ({cur} seats)")))
                }),
            };
            match self.opener.obligate(ob) {
                Ok(true) => tell(format!("pain:{slug} named by {} seats ({}); {info}. Obligation {PREFIX_PAIN}{slug}", seats.len(), sorted.join(", ")),
                                 format!("mood/pain/{slug}")),
                Ok(false) => {}
                Err(e) => failed.push(format!("{PREFIX_PAIN}{slug}: {e}")),
            }
        }
        for low in &st.low_ratings {
            let info = self.shared.owned_info(rows.as_ref().map(|r| owned_for_seat(r, &low.seat)).map_err(Clone::clone));
            let reason = low.blocker.clone().or_else(|| low.why.clone()).unwrap_or_else(|| "no reason".into());
            let why = format!("@{} rated {}/5 ({reason}); {info}", low.seat, low.rating);
            let (shared, seat_d) = (Arc::clone(&self.shared), low.seat.clone());
            let ob = Obligation {
                id: format!("{PREFIX_LOW}{}", low.seat), owner: lead.clone().unwrap_or_else(|| "unowned".into()), deadline,
                remedy: REMEDY.into(), args: json!({"seat": low.seat, "rating": low.rating, "lead": lead}), why,
                keep_breached: false, revisable: None, inputs: mood_inputs(),
                discharge: Box::new(move |t| {
                    if let Ok(Some((id, owner))) = shared.rows().map(|r| owned_for_seat(&r, &seat_d)) {
                        return Ok(Some(format!("owned row exists: {id} (@{owner})")));
                    }
                    let st = shared.refresh(crate::bodies::epoch(t));
                    Ok((!st.low_ratings.iter().any(|x| x.seat == seat_d)).then(|| format!("@{seat_d} no longer has an active low rating")))
                }),
            };
            match self.opener.obligate(ob) {
                Ok(true) => tell(format!("@{} rated {}/5 ({reason}); {info}. Obligation {PREFIX_LOW}{}", low.seat, low.rating, low.seat),
                                 format!("mood/low/{}", low.seat)),
                Ok(false) => {}
                Err(e) => failed.push(format!("{PREFIX_LOW}{}: {e}", low.seat)),
            }
        }
        let _ = now;
        failed
    }
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = crate::bodies::epoch(ctx.now);
        let st = hold(&self.shared.state).clone();
        let key = self.key(&st);
        if self.last_key.as_deref() == Some(key.as_str()) {
            return Outcome::Unchanged;
        }
        self.last_key = Some(key);
        if !on(&self.shared.seams.setting, "alive.mood") {
            return Outcome::Changed;
        }
        let failed = self.fire(&st, now, ctx.now);
        if failed.is_empty() { Outcome::Changed } else { Outcome::Failed(failed.join("; ")) }
    }
}

/// The `mood` projection: it folds the mood files when one moves and every `bones.poll_s` (a check-in ages past
/// `mood.fresh_s` with no file moving), and its result moving is what wakes the subscription (gen3 `subscribe(..., "mood", ...)`).
struct Projection {
    shared: Arc<Shared>,
    last: Option<String>,
}

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(num(&self.shared.seams.setting, "bones.poll_s", 60.0).max(1.0)));
        let st = self.shared.refresh(crate::bodies::epoch(ctx.now));
        let mut lows: Vec<(&String, i64)> = st.low_ratings.iter().map(|l| (&l.seat, l.rating)).collect();
        lows.sort();
        let print = format!("{:?}|{:?}|{lows:?}", st.counts, st.pain_seats);
        if self.last.as_deref() == Some(print.as_str()) {
            return Outcome::Unchanged;
        }
        self.last = Some(print);
        Outcome::Changed
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let now = crate::bodies::now_epoch();
        Some(lines(&self.shared.refresh(now), now))
    }
}

/// gen3 `post`: the lead is told the obligation is still unaddressed after 24h.
fn post(tell: Option<&fleetd_bones::bnw::Tell>, b: &Breach) -> Answer {
    let Some(lead) = b.args.get("lead").and_then(Value::as_str).filter(|l| !l.is_empty()) else {
        return Answer::Done("no lead to tell".into());
    };
    let Some(tell) = tell else { return Answer::Done("post undelivered: no delivery is bound here".into()) };
    match tell(lead, &format!("[ACT] @{lead} {} is still unaddressed after 24h: {}", b.id, b.why), &format!("mood/breach/{}", b.id)) {
        Ok(()) => Answer::Done(format!("posted {lead}")),
        Err(e) => Answer::Done(format!("post undelivered: {e}")),
    }
}

/// Mount `fleet q mood`, the `mood-obligations` subscription and the `mood-wake` remedy over `global`.
pub fn mount(bones: &Bones, global: &Path, seams: Seams) -> Result<(), String> {
    let shared = Arc::new(Shared {
        global: global.to_path_buf(),
        seams,
        state: Mutex::new(MoodState::default()),
        cache: Mutex::new(MoodCache::default()),
    });
    let tell = shared.seams.tell.clone();
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| post(tell.as_ref(), b)))?;
    // The subscription is mounted before the projection it reads, so the projection's start fold wakes it.
    bones.mount(SUB, Mount { inputs: vec![Input::Job(PROJECTION.into())], due_in: None, at_start: false,
                             doc: "N seats naming one pain, or a low rating, opens an obligation on the lead".into(),
                             body: Box::new(Sub { shared: Arc::clone(&shared), opener: bones.opener(), last_key: None }) })?;
    let state = global.join(".state");
    let inputs = vec![Input::File(state.join("seat-mood.jsonl")), Input::Dir(state.join("seat-mood"))];
    bones.project("mood", 2, Mount { inputs, due_in: None, at_start: true, doc: "seat mood rollup and pain obligations".into(),
                                     body: Box::new(Projection { shared, last: None }) })
}

/// The instant of an epoch, for a test's clock.
pub fn instant(at: f64) -> std::time::SystemTime {
    fleetd_infra::time::safe_system_time(at.max(0.0))
}
