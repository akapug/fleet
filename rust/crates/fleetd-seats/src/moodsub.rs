//!   (2a) when `mood.obligation_seats` seats name the same pain inside `mood.fresh_s`, one obligation `mood-pain/<slug>`
//!   lands on the lead naming the pain, the seats, and whether an owned row already exists; it clears when one does
//!   or fewer seats name it;
//!   (2b) when any seat rates `mood.obligation_low_rating` (3) or under, or says an unhappy word, `mood-low/<seat>`,
//!   owned by the keeper of agents (`fleet expert who agents`), else its lead; only the seat's own better rating
//!   ends it, and after 30 minutes with no row answering it the lead is told;
//!   (3)  when the cure for a named pain is in the live release, the seats that named it are asked once to check in again.

use fleetd_infra::filecache::FileStamp;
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
pub const PREFIX_BLOCKER: &str = "mood-blocker/";
pub const PREFIX_ASK: &str = "mood-ask/";
pub const REMEDY: &str = "mood-wake";
const HELPER_WAIT_S: u64 = 1800;
/// A rating at or under this is unhappy when `mood.obligation_low_rating` is not set.
const LOW_RATING: f64 = 3.0;
const DEFAULT_RECHECK_MESSAGE: &str = "The cure for pain:%(slug)s is in live release %(release)s. Rate it: `fleet seat mood set <word> --rating 1-5`: does it still pain you?";
const MEASURED: &str = ".measured";
/// The span a measured reading is scored over, and how new it may be to read as the seat plainly working
/// ([`measured_working`]). Read by both generations' sides of the ask (this module and `fleetd-hooks`' mood-ask door).
pub const MEASURED_WINDOW_KEY: &str = "mood.measured_window_s";
pub const MEASURED_WINDOW_DEFAULT: f64 = 3600.0;
const LINE_MAX: usize = 200;
/// A seat's measured reading: `<seat>.measured`, which `fleetd-hooks`' `note_measured_mood` writes on every delivered
/// answer. `cause` is what [`measured_working`] reads; the older generations wrote `state` and `at` and no `cause`.
#[derive(Clone, Debug)]
pub struct Measured {
    pub state: String,
    pub at: f64,
    pub cause: Option<String>,
}

impl Measured {
    fn of(got: &Value) -> Option<Measured> {
        let state = got.get("state")?.as_str()?.to_owned();
        let at = got.get("at").filter(|v| v.is_number())?.as_f64()?;
        Some(Measured { state, at, cause: got.get("cause").and_then(Value::as_str).map(str::to_owned) })
    }
}

pub const LEVELS: [(i64, &str); 5] = [(5, "happy"), (4, "content"), (3, "so-so"), (2, "unhappy"), (1, "very unhappy")];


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

const MOOD_FILE_CACHE_CAP: usize = 1024;
const OWNED_CACHE_CAP: usize = 128;
const FRICTION_CACHE_CAP: usize = 64;
const FRICTION_PROOF_BYTES: usize = 64;
type HistoryMap = BTreeMap<String, (Value, f64)>;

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
            let seat = seat.to_lowercase();
            out.insert(format!("{RATED}{seat}{RATED}{at:020.3}"), (row.clone(), at));
            out.insert(seat, (row, at));
        }
    }
}

/// Begins the history map's key of one check-in, `\u{1}<seat>\u{1}<time>`: it sorts before every seat's own.
const RATED: char = '\u{1}';

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryKey {
    Absent,
    Stamp(FileStamp),
    Uncached,
}

/// Stat-keyed, directory-pruned cache for one mounted `q:mood` projection: avoids re-reading and re-parsing
/// unchanged `seat-mood.jsonl.1`, `seat-mood.jsonl`, `seat-mood/*.json`, `seat-mood/*.measured`, and
/// `seat-mood/*.asked` files on every single `.measured` dir-mtime bump or `bones.poll_s` tick.
#[derive(Default)]
struct MoodCache {
    rotated: Option<(FileStamp, HistoryMap)>,
    live: Option<(FileStamp, HistoryMap)>,
    merged: Option<(HistoryKey, HistoryKey, Arc<HistoryMap>)>,
    json_files: BTreeMap<String, (FileStamp, Option<(Report, bool)>)>,
    measured_files: BTreeMap<String, (FileStamp, Option<Measured>)>,
    asked_files: BTreeMap<String, (FileStamp, Option<Vec<f64>>)>,
}

impl MoodCache {
    fn read_jsonl_slot(path: &Path, slot: &mut Option<(FileStamp, HistoryMap)>) -> (HistoryKey, Option<HistoryMap>) {
        let before = fleetd_infra::filecache::settled_file(path);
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
                    if fleetd_infra::filecache::settled_file(path).is_some_and(|(after, settled)| settled && after == stamp) {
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
        pass: &mut BTreeMap<String, Option<(Report, bool)>>,
    ) -> Option<(Report, bool)> {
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
        let before = fleetd_infra::filecache::settled_file(&path);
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
            let is_system = g.get("kind").is_some_and(|k| !k.is_null() && k != false && k != "");
            reading(&g, at, None).map(|r| (r, is_system))
        });
        if let Some((stamp, true)) = before {
            if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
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
        pass: &mut BTreeMap<String, Option<Measured>>,
    ) -> Option<Measured> {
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
        let before = fleetd_infra::filecache::settled_file(&path);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_val)) = self.measured_files.get(&fname) {
                if *cached_stamp == stamp {
                    let res = cached_val.clone();
                    pass.insert(fname, res.clone());
                    return res;
                }
            }
        }
        let parsed = read_json(&path).and_then(|got| Measured::of(&got));
        if let Some((stamp, true)) = before {
            if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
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

    fn own_report_direct(&mut self, mdir: &Path, seat: &str) -> Option<(Report, bool)> {
        let key = seat.to_lowercase();
        if !seat_ok(&key) {
            return None;
        }
        let fname = format!("{key}.json");
        let path = mdir.join(&fname);
        let before = fleetd_infra::filecache::settled_file(&path);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_report)) = self.json_files.get(&fname) {
                if *cached_stamp == stamp {
                    return cached_report.clone();
                }
            }
        }
        let parsed = read_json(&path).and_then(|g| {
            let at = g.get("at").and_then(Value::as_f64);
            let is_system = g.get("kind").is_some_and(|k| !k.is_null() && k != false && k != "");
            reading(&g, at, None).map(|r| (r, is_system))
        });
        if let Some((stamp, true)) = before {
            if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                if self.json_files.len() < MOOD_FILE_CACHE_CAP || self.json_files.contains_key(&fname) {
                    self.json_files.insert(fname, (stamp, parsed.clone()));
                }
            } else {
                self.json_files.remove(&fname);
            }
        } else {
            self.json_files.remove(&fname);
        }
        parsed
    }

    fn raw_measured_direct(&mut self, mdir: &Path, seat: &str) -> Option<Measured> {
        let key = seat.to_lowercase();
        if !seat_ok(&key) {
            return None;
        }
        let fname = format!("{key}{MEASURED}");
        let path = mdir.join(&fname);
        let before = fleetd_infra::filecache::settled_file(&path);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_val)) = self.measured_files.get(&fname) {
                if *cached_stamp == stamp {
                    return cached_val.clone();
                }
            }
        }
        let parsed = read_json(&path).and_then(|got| Measured::of(&got));
        if let Some((stamp, true)) = before {
            if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                if self.measured_files.len() < MOOD_FILE_CACHE_CAP || self.measured_files.contains_key(&fname) {
                    self.measured_files.insert(fname, (stamp, parsed.clone()));
                }
            } else {
                self.measured_files.remove(&fname);
            }
        } else {
            self.measured_files.remove(&fname);
        }
        parsed
    }

    fn asked_times(&mut self, mdir: &Path, listed: Option<&BTreeSet<&str>>, seat: &str) -> Vec<f64> {
        let key = seat.to_lowercase();
        if !seat_ok(&key) {
            return Vec::new();
        }
        let fname = format!("{key}.asked");
        if listed.is_some_and(|l| !l.contains(fname.as_str())) {
            self.asked_files.remove(&fname);
            return Vec::new();
        }
        let path = mdir.join(&fname);
        let before = fleetd_infra::filecache::settled_file(&path);
        if let Some((stamp, true)) = before {
            if let Some((cached_stamp, cached_asks)) = self.asked_files.get(&fname) {
                if *cached_stamp == stamp {
                    return cached_asks.clone().unwrap_or_default();
                }
            }
        }
        let parsed: Option<Vec<f64>> = read_json(&path).map(|d| {
            d.get("asks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_f64)
                .collect()
        });
        if let Some((stamp, true)) = before {
            if fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, settled)| settled && after == stamp) {
                if self.asked_files.len() < MOOD_FILE_CACHE_CAP || self.asked_files.contains_key(&fname) {
                    self.asked_files.insert(fname, (stamp, parsed.clone()));
                }
            } else {
                self.asked_files.remove(&fname);
            }
        } else {
            self.asked_files.remove(&fname);
        }
        parsed.unwrap_or_default()
    }
}

fn combine_latest(own: Option<(Report, bool)>, seat: &str, history: &HistoryMap) -> Option<(Report, bool)> {
    if let Some((row, at)) = history.get(&seat.to_lowercase()) {
        let lane = row.get("lane").and_then(Value::as_str).filter(|l| lane_ok(l));
        if let Some(lane) = lane {
            if own.as_ref().is_none_or(|(o, _)| *at >= o.at.trunc()) {
                return reading(row, Some(*at), Some(lane.to_owned())).map(|r| (r, false)).or(own);
            }
        }
    }
    own
}

/// The seat's latest real (non-system) check-in timestamp: a system `kind: "limit"` row flags a blocker without
/// counting as the seat answering its mood asks, so ask-staleness falls back to the seat's last real check-in in history.
fn real_checkin_at(entry: Option<&(Report, bool)>, seat: &str, history: &HistoryMap) -> Option<f64> {
    if let Some((r, false)) = entry {
        return Some(r.at);
    }
    history.get(&seat.to_lowercase()).map(|(_, at)| *at)
}

fn reading(got: &Value, at: Option<f64>, lane: Option<String>) -> Option<Report> {
    let word = got.get("word")?.as_str().filter(|w| word_ok(w))?;
    let at = at?;
    let txt = |k: &str| got.get(k).and_then(Value::as_str).filter(|v| !v.is_empty() && one_line(v)).map(|v| v.chars().take(LINE_MAX).collect());
    let rating = got.get("rating").and_then(Value::as_i64).filter(|r| (1..=5).contains(r) && !got["rating"].is_boolean());
    Some(Report { word: word.into(), at, rating, why: txt("why"), blocker: txt("blocker"), win: txt("win"), lane })
}

pub fn checkins(state_dir: &Path) -> BTreeMap<String, (Value, f64)> {
    let mut out = BTreeMap::new();
    let path = state_dir.join("seat-mood.jsonl");
    for file in [state_dir.join("seat-mood.jsonl.1"), path] {
        let Ok(Some(bytes)) = crate::wake::read::read_regular(&file) else { continue };
        parse_checkins_bytes(&bytes, &mut out);
    }
    out.retain(|k, _| !k.starts_with(RATED));
    out
}

pub fn latest(state_dir: &Path, seat: &str, history: &BTreeMap<String, (Value, f64)>) -> Option<Report> {
    let path = seat_file(state_dir, seat)?;
    let own = read_json(&path).and_then(|g| {
        let at = g.get("at").and_then(Value::as_f64);
        let is_system = g.get("kind").is_some_and(|k| !k.is_null() && k != false && k != "");
        reading(&g, at, None).map(|r| (r, is_system))
    });
    combine_latest(own, seat, history).map(|(r, _)| r)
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

pub fn measured_working(cause: Option<&str>, at: f64, now: f64, window_s: f64) -> bool {
    cause == Some("none") && (now - at).max(0.0) <= window_s
}

/// [`measured_working`] over one reading and a seat's own settings: the window is [`MEASURED_WINDOW_KEY`], read
/// the same way on both sides of the ask.
pub fn measured_working_reading(s: &Setting, cause: Option<&str>, at: f64, now: f64) -> bool {
    measured_working(cause, at, now, num(s, MEASURED_WINDOW_KEY, MEASURED_WINDOW_DEFAULT))
}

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


#[derive(Clone, Debug)]
pub struct Low {
    pub seat: String,
    pub at: f64,
    pub rating: i64,
    pub blocker: Option<String>,
    pub why: Option<String>,
    pub pains: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct LiveRow {
    pub seat: String,
    pub checkin_at: Option<f64>,
    pub word: Option<String>,
    pub measured_at: f64,
    pub state: String,
    pub working: bool,
    pub stale: bool,
}

#[derive(Clone, Debug)]
pub struct Flagged {
    pub seat: String,
    pub at: f64,
    pub rating: Option<i64>,
    pub blocker: Option<String>,
    pub why: Option<String>,
    pub pains: Vec<String>,
}

/// A live seat whose check-in is stale while the mood-ask rung's marks (`<key>.asked`) went unanswered: the ask is delivered inside the seat's prompt and nothing else escalates it.
#[derive(Clone, Debug)]
pub struct AskStale {
    pub seat: String,
    pub unanswered: usize,
    pub occasion: f64,
}

#[derive(Clone, Debug, Default)]
pub struct MoodState {
    /// Every check-in of the last 24 hours, as its history row and time.
    pub said: Vec<(Value, f64)>,
    /// The last 24 hours' mood asks of each agent asked, one that rests, sleeps or is walled left out.
    pub asked: BTreeMap<String, Vec<f64>>,
    pub counts: BTreeMap<i64, i64>,
    pub pain_seats: BTreeMap<String, Vec<String>>,
    pub low_ratings: Vec<Low>,
    pub flagged: Vec<Flagged>,
    pub ask_stale: Vec<AskStale>,
    pub top_pain: Option<(String, usize)>,
    pub live: Vec<LiveRow>,
    pub stale_s: f64,
}

/// Whether `seat` rests or is set aside right now (its rest record stands, or its archive record has not ended). A record
/// that does not read is no hold, as the seat-health Tick reads it (`health_read::seat_hold`).
fn held_aside(global: &Path, seat: &str, now: f64) -> bool {
    use crate::wake::{read::rest_record, rest, Reader};
    if matches!(rest_record(global, seat), Reader::Read(r) if !rest::over(&r, now)) {
        return true;
    }
    matches!(crate::record::archive_live(global, seat), Ok((Some(_), None)))
}

/// A measurement can refresh the mood level, never the words that opened a blocker.
/// A check-in that says how its seat is: a rating, or an unhappy word.
#[derive(Clone)]
struct Verdict {
    word: String,
    rating: Option<i64>,
    blocker: Option<String>,
    why: Option<String>,
    at: f64,
}

impl Verdict {
    fn low(&self, bar: i64, unhappy: &BTreeSet<String>) -> bool {
        self.rating.map_or_else(|| unhappy.contains(&self.word), |r| r <= bar)
    }

    fn report(&self) -> Report {
        Report { word: self.word.clone(), rating: self.rating, blocker: self.blocker.clone(), why: self.why.clone(), at: self.at, win: None, lane: None }
    }
}

fn verdict_of(r: &Report, unhappy: &BTreeSet<String>) -> Option<Verdict> {
    (r.rating.is_some() || unhappy.contains(&r.word))
        .then(|| Verdict { word: r.word.clone(), rating: r.rating, blocker: r.blocker.clone(), why: r.why.clone(), at: r.at })
}

/// The seat's last rated check-in in the history.
fn last_rated(history: &HistoryMap, seat: &str) -> Option<Verdict> {
    let from = format!("{RATED}{}{RATED}", seat.to_lowercase());
    let (row, at) = history.range(from.clone()..).take_while(|(k, _)| k.starts_with(&from))
        .filter(|(_, (row, _))| row.get("rating").is_some_and(Value::is_i64)).last()?.1;
    let text = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_owned);
    Some(Verdict { word: text("word").unwrap_or_default(), rating: row.get("rating").and_then(Value::as_i64),
                   blocker: text("blocker"), why: text("why"), at: *at })
}

/// Each seat's last verdict in the check-in history, by its lowercase name.
fn verdicts(state_dir: &Path, unhappy: &BTreeSet<String>) -> BTreeMap<String, Verdict> {
    let (rows, _) = crate::mood::history_rows(state_dir);
    let mut out = BTreeMap::new();
    for row in rows.iter().filter(|r| !fleetd_infra::json::truthy_opt(r.get("kind"))) {
        let Some(seat) = row.get("seat").and_then(Value::as_str) else { continue };
        let at = row.get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::UtcTimestamp::parse_utc_seconds)
            .map_or_else(|| row.get("at").and_then(Value::as_f64), |t| Some(t.as_unix_f64()));
        let text = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_owned);
        let (Some(at), Some(word)) = (at, text("word")) else { continue };
        let v = Verdict { word, rating: row.get("rating").and_then(Value::as_i64), blocker: text("blocker"), why: text("why"), at };
        if v.rating.is_some() || unhappy.contains(&v.word) {
            out.insert(seat.to_lowercase(), v);
        }
    }
    out
}

/// Apply the same check-in clock at projection and at the obligation's deadline.
fn blocker_current(global: &Path, s: &Setting, seat: &str, at: f64, now: f64, fresh_s: f64) -> bool {
    let age = (now - at).max(0.0);
    age <= fresh_s || (age <= num(s, "mood.blocker_hold_s", 259_200.0) && !held_aside(global, seat, now))
}

pub fn refresh(global: &Path, s: &Setting, now: f64) -> MoodState {
    let mut cache = MoodCache::default();
    refresh_with_cache(global, None, s, now, &mut cache)
}

fn refresh_with_cache(global: &Path, state_root: Option<&Path>, s: &Setting, now: f64, cache: &mut MoodCache) -> MoodState {
    let front_dir = global.join("fleetd-front");
    let seats_root = state_root.unwrap_or_else(|| if front_dir.is_dir() { front_dir.as_path() } else { global });
    let is_test = |seat: &str| {
        crate::record::record_read(seats_root, seat)
            .ok()
            .flatten()
            .is_some_and(|rec| crate::record::is_test_seat(&rec))
    };
    let state_dir = global.join(".state");
    let fresh_s = num(s, "mood.fresh_s", 86_400.0);
    let low_bar = num(s, "mood.obligation_low_rating", LOW_RATING) as i64;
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
    cache.asked_files.retain(|k, _| listed_set.contains(k.as_str()));
    let history = cache.checkins(&state_dir);
    let day = history.range(RATED.to_string()..).take_while(|(k, _)| k.starts_with(RATED)).filter(|(_, (_, at))| now - at <= 86_400.0);
    let said: Vec<(Value, f64)> = day.map(|(_, v)| v.clone()).collect();
    let mut pass_json = BTreeMap::new();
    let mut pass_measured = BTreeMap::new();
    let mut seats: Vec<String> = listed.iter().filter_map(|n| n.strip_suffix(".json")).map(str::to_owned).collect();
    let own: BTreeSet<String> = seats.iter().cloned().collect();
    let laned: BTreeSet<String> = history.iter().filter(|(_, (row, _))| row.get("lane").is_some_and(|l| !l.is_null() && l != "")).map(|(k, _)| k.clone()).filter(|k| !k.starts_with(RATED)).collect();
    seats.extend(laned.difference(&own).cloned());
    let mut st = MoodState { said, counts: LEVELS.iter().map(|(l, _)| (*l, 0)).collect(), ..MoodState::default() };
    for seat in &seats {
        if is_test(seat) {
            continue;
        }
        let own_report = cache.own_report(&mdir, &listed_set, seat, &mut pass_json);
        let report = combine_latest(own_report, seat, &history).map(|(r, _)| r);
        let mut lvl = level(report.as_ref(), &happy, &unhappy);
        let mut stale = report.as_ref().is_some_and(|r| (now - r.at).max(0.0) > fresh_s);
        if report.is_none() || stale {
            let meas = cache.raw_measured(&mdir, &listed_set, seat, &mut pass_measured)
                .and_then(|m| levels.get(&m.state).map(|&mlvl| (m.state, mlvl, m.at)));
            if let Some((_, mlvl, at)) = meas.filter(|m| (now - m.2).max(0.0) <= fresh_s) {
                let _ = at;
                (lvl, stale) = (Some(mlvl), false);
            }
        }
        if let (Some(l), false) = (lvl, stale) {
            *st.counts.entry(l).or_insert(0) += 1;
        }
        let Some(r) = report else { continue };
        let pains = extract_pains(&r, &known);
        let blocked = r.blocker.is_some() || !pains.is_empty();
        let low = verdict_of(&r, &unhappy).or_else(|| last_rated(&history, seat)).filter(|v| v.low(low_bar, &unhappy));
        if stale && !blocked && low.is_none() {
            continue;
        }
        if (blocked || low.is_some()) && !blocker_current(global, s, seat, r.at, now, fresh_s) {
            continue;
        }
        if !stale {
            for slug in &pains {
                st.pain_seats.entry(slug.clone()).or_default().push(seat.clone());
            }
        }
        if let Some(v) = low {
            let pains = extract_pains(&v.report(), &known);
            st.low_ratings.push(Low { seat: seat.clone(), at: v.at, rating: v.rating.unwrap_or(2), blocker: v.blocker, why: v.why, pains });
        }
        if blocked {
            st.flagged.push(Flagged { seat: seat.clone(), at: r.at, rating: r.rating, blocker: r.blocker.clone(),
                                      why: r.why.clone(), pains });
        }
    }
    let mut ranked: Vec<(&String, usize)> = st.pain_seats.iter().map(|(k, v)| (k, v.len())).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    st.top_pain = ranked.first().map(|(k, n)| ((*k).clone(), *n));
    st.stale_s = num(s, "mood.checkin_stale_s", 43_200.0);
    let measured_names: BTreeSet<String> = listed.iter().filter_map(|n| n.strip_suffix(MEASURED)).map(str::to_owned).collect();
    for seat in measured_names {
        if is_test(&seat) || !crate::record::record_exists(seats_root, &seat) {
            continue;
        }
        let meas = cache.raw_measured(&mdir, &listed_set, &seat, &mut pass_measured)
            .and_then(|m| levels.get(&m.state).map(|&mlvl| (m, mlvl)));
        let Some((meas, _)) = meas.filter(|(m, _)| now - m.at <= st.stale_s) else { continue };
        let own_report = cache.own_report(&mdir, &listed_set, &seat, &mut pass_json);
        let entry = combine_latest(own_report, &seat, &history);
        let checkin_at = real_checkin_at(entry.as_ref(), &seat, &history);
        st.live.push(LiveRow { seat, word: entry.map(|(r, _)| r.word), measured_at: meas.at, state: meas.state.clone(),
                               working: measured_working_reading(s, meas.cause.as_deref(), meas.at, now),
                               stale: checkin_at.is_none_or(|c| now - c > st.stale_s), checkin_at });
    }
    st.live.sort_by(|a, b| (a.checkin_at.is_some(), a.checkin_at.unwrap_or(0.0)).partial_cmp(&(b.checkin_at.is_some(), b.checkin_at.unwrap_or(0.0)))
        .unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.seat.cmp(&b.seat)));
    for seat in listed.iter().filter_map(|n| n.strip_suffix(".asked"))
        .filter(|seat| !held_aside(global, seat, now) && !is_test(seat)) {
        let mut asks = cache.asked_times(&mdir, Some(&listed_set), seat);
        asks.retain(|a| now - a <= 86_400.0);
        if !asks.is_empty() {
            asks.sort_by(f64::total_cmp);
            st.asked.insert(seat.to_owned(), asks);
        }
    }
    let ask_bar = num(s, "mood.obligation_unanswered_asks", 2.0).max(1.0) as usize;
    let seat_words = words(s, fleetd_infra::seatkeeps::KEY);
    let asked_for_mood = |seat: &str| !fleetd_infra::seatkeeps::drops(seat_words.iter().map(String::as_str), seat, "mood");
    for row in st.live.iter().filter(|r| r.stale && !r.working && asked_for_mood(&r.seat) && !held_aside(global, &r.seat, now)) {
        let asks = cache.asked_times(&mdir, Some(&listed_set), &row.seat);
        let unanswered = asks.iter().filter(|a| row.checkin_at.is_none_or(|c| **a > c)).count();
        if unanswered >= ask_bar {
            st.ask_stale.push(AskStale { seat: row.seat.clone(), unanswered, occasion: row.checkin_at.unwrap_or(0.0) });
        }
    }
    st
}

fn ago(seconds: f64) -> String {
    fleetd_infra::time::ago_words(seconds)
}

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
    if !st.flagged.is_empty() {
        let flagged = st.flagged.iter().map(|f| format!("@{} ({})", f.seat,
            f.blocker.clone().or_else(|| f.why.clone()).unwrap_or_else(|| "blocker".into()))).collect::<Vec<_>>().join(", ");
        out.push(format!("  blockers/pains ({}): {flagged}", st.flagged.len()));
    }
    if !st.ask_stale.is_empty() {
        let asks = st.ask_stale.iter().map(|a| format!("@{} (asked {} times, no answer)", a.seat, a.unanswered)).collect::<Vec<_>>().join(", ");
        out.push(format!("  unanswered mood asks ({}): {asks}", st.ask_stale.len()));
    }
    let stale = st.live.iter().filter(|r| r.stale).count();
    out.push(format!("  check-ins: {stale} of {} live seats stale (older than {}, mood.checkin_stale_s)", st.live.len(), ago(st.stale_s)));
    let age = |at: Option<f64>| at.map_or_else(|| "never".into(), |a| format!("{} ago", ago(now - a)));
    for r in &st.live {
        out.push(format!("    {:<36} check-in {:<8} {:<12} measured {} {}{}", r.seat, age(r.checkin_at), r.word.as_deref().unwrap_or("-"),
                         r.state, age(Some(r.measured_at)), if r.stale { "  STALE" } else { "" }));
    }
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

fn has_ref(r: &Map<String, Value>, needle: &str) -> bool {
    r.get("refs")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(needle)))
}

fn title_contains_lower(r: &Map<String, Value>, needle: &str) -> bool {
    let raw = r.get("title").and_then(Value::as_str).unwrap_or("");
    if needle.is_empty() {
        return true;
    }
    if raw.is_ascii() && needle.is_ascii() {
        if needle.bytes().any(|b| b.is_ascii_uppercase()) {
            return false;
        }
        let h = raw.as_bytes();
        let n = needle.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h.windows(n.len()).any(|w| w.iter().zip(n.iter()).all(|(a, b)| a.to_ascii_lowercase() == *b));
    }
    raw.to_lowercase().contains(needle)
}

fn title_matches_pain(r: &Map<String, Value>, seat_pain: &str, pain_tag: &str, slug: &str) -> bool {
    let raw = r.get("title").and_then(Value::as_str).unwrap_or("");
    if slug.is_empty() {
        return true;
    }
    if raw.is_ascii() && slug.is_ascii() {
        return title_contains_lower(r, slug);
    }
    let lower = raw.to_lowercase();
    lower.contains(seat_pain) || lower.contains(pain_tag) || lower.contains(slug)
}

#[cfg(test)]
thread_local! {
    static CURED_SCAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OWNED_PAIN_SCAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OWNED_SEAT_SCAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn owned_for_pain<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, slug: &str) -> Option<(String, String)> {
    #[cfg(test)]
    OWNED_PAIN_SCAN_CALLS.with(|c| c.set(c.get() + 1));
    let fc_ref = format!("friction-cause:pain|{slug}");
    let mood_ref = format!("mood:{slug}");
    let seat_pain = format!("seat pain: {slug}");
    let pain_tag = format!("pain:{slug}");
    open_owned(rows).find(|(_, r)| {
        has_ref(r, &fc_ref) || has_ref(r, &mood_ref) || title_matches_pain(r, &seat_pain, &pain_tag, slug)
    }).map(|(id, r)| (id.clone(), r["owner"].as_str().unwrap_or("").to_owned()))
}

/// [`owned_for_pain`] over only one project's rows: a pain is a word, and a row of another project that holds it is no
/// row of this agent's, so its owner hears nothing of it. A seat with no project takes any, as before.
fn owned_for_pain_in(rows: &Union, slug: &str, project: Option<&str>) -> Option<(String, String)> {
    let Some(project) = project else { return owned_for_pain(rows, slug) };
    let ours: BTreeMap<String, &Map<String, Value>> = rows.iter()
        .filter(|(_, r)| r.get("project").and_then(Value::as_str) == Some(project))
        .map(|(id, r)| (id.clone(), std::borrow::Borrow::borrow(r))).collect();
    owned_for_pain(&ours, slug)
}

pub fn owned_for_seat<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, seat: &str) -> Option<(String, String)> {
    owned_for_seat_where(rows, seat, |_| true)
}

/// [`owned_for_seat`] over only the rows `takes` accepts.
fn owned_for_seat_where<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, seat: &str, takes: impl Fn(&str) -> bool)
    -> Option<(String, String)> {
    #[cfg(test)]
    OWNED_SEAT_SCAN_CALLS.with(|c| c.set(c.get() + 1));
    let (seat_ref, mood_ref) = (format!("seat:{seat}"), format!("mood:{seat}"));
    open_owned(rows).find(|(id, r)| (has_ref(r, &seat_ref) || has_ref(r, &mood_ref)) && takes(id))
        .map(|(id, r)| (id.clone(), r["owner"].as_str().unwrap_or("").to_owned()))
}

/// `mood.lead_seat`: the one seat that, when set, owns every mood obligation and gets the state-line clause.
pub fn lead_seat(s: &Setting) -> Option<String> {
    Some(text(s, "mood.lead_seat")).filter(|t| !t.is_empty())
}

/// Who owns a fleet-wide mood obligation (a pain N seats name): `mood.lead_seat`, else `seats.integrator_seat`;
/// Err says why nobody does.
pub fn fleet_owner(s: &Setting) -> Result<String, String> {
    lead_seat(s)
        .or_else(|| Some(text(s, "seats.integrator_seat")).filter(|t| !t.is_empty()))
        .ok_or_else(|| "mood.lead_seat and seats.integrator_seat are both empty".to_owned())
}

pub fn is_lead_seat(s: &Setting, seat: Option<&str>) -> bool {
    let Some(seat) = seat.filter(|n| !n.is_empty()) else { return false };
    lead_seat(s).is_some_and(|lead| seat.eq_ignore_ascii_case(&lead))
}

fn estate_root(global: &Path, s: &Setting) -> Option<PathBuf> {
    let mut raw = text(s, crate::seathooks::ESTATE_ROOT_KEY);
    if raw.is_empty() {
        raw = text(s, crate::seathooks::ESTATE_ROOT_LEGACY_KEY);
    }
    if !raw.is_empty() {
        let home = std::env::var("HOME").unwrap_or_default();
        let expanded = raw.replace("{global}", &global.to_string_lossy()).replace('~', &home);
        return Some(PathBuf::from(expanded));
    }
    crate::duty::settings::release_roots(global).map(|(root, _)| root)
}

/// `(commit, rel_at)` of the live release under the configured release estate root.
fn live_release(global: &Path, s: &Setting) -> Option<(String, f64)> {
    let root = estate_root(global, s)?;
    let commit = crate::record::estate_live_release_commit(&root)?;
    let link = root.join("live");
    let mtime = |p: &Path, symlink: bool| -> Option<f64> {
        let meta = if symlink { std::fs::symlink_metadata(p).ok()? } else { std::fs::metadata(p).ok()? };
        meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
    };
    let rel_at = mtime(&link, true).or_else(|| mtime(&link, false))?;
    Some((commit, rel_at))
}

fn cured_in_live_release(rows: &Union, slug: &str, rel_commit: &str, rel_at: f64) -> Option<(String, f64)> {
    #[cfg(test)]
    CURED_SCAN_CALLS.with(|c| c.set(c.get() + 1));
    let fc_ref = format!("friction-cause:pain|{slug}");
    let mood_ref = format!("mood:{slug}");
    let seat_pain = format!("seat pain: {slug}");
    let pain_tag = format!("pain:{slug}");
    for r in rows.values() {
        let state = r.get("state").or_else(|| r.get("status")).and_then(Value::as_str).unwrap_or("");
        if !CLOSED.contains(&state) {
            continue;
        }
        let closed_at = r.get("closed")
            .and_then(Value::as_object)
            .and_then(|c| c.get("at"))
            .filter(|v| v.is_number())
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite());
        if !closed_at.is_some_and(|at| at <= rel_at) {
            continue;
        }
        let matches = has_ref(r, &fc_ref)
            || has_ref(r, &mood_ref)
            || title_matches_pain(r, &seat_pain, &pain_tag, slug);
        if matches {
            return Some((rel_commit.to_owned(), rel_at));
        }
    }
    None
}

fn phrase(shared: &Shared, seat: Option<&str>, now: f64) -> Option<String> {
    let s = &shared.seams.setting;
    let want_clause = s("mood.state_clause").as_bool().unwrap_or(true);
    if !want_clause || !on(s, "alive.mood") || !is_lead_seat(s, seat) {
        return None;
    }
    let st = shared.refresh(now);
    let parts: Vec<String> = LEVELS.iter()
        .filter_map(|&(lvl, word)| {
            let n = st.counts.get(&lvl).copied().unwrap_or(0);
            (n > 0).then(|| format!("{n} {word}"))
        })
        .collect();
    let faces_str = if parts.is_empty() { "no fresh mood".to_owned() } else { parts.join(", ") };
    let top_pain_str = st.top_pain.as_ref()
        .filter(|(_, n)| *n > 0)
        .map(|(slug, n)| format!(" (top pain: {slug}, {n} seats)"))
        .unwrap_or_default();
    let stale_n = st.live.iter().filter(|r| r.stale).count();
    let stale_str = if stale_n > 0 {
        format!("; {stale_n} of {} live seats' check-ins stale", st.live.len())
    } else {
        String::new()
    };
    let clause_text = format!("mood: {faces_str}{top_pain_str}{stale_str}");
    if let Some(seat_name) = seat.filter(|n| !n.is_empty()) {
        let mut shown = hold(&shared.last_shown);
        if shown.get(seat_name).map(String::as_str) == Some(clause_text.as_str()) {
            return None;
        }
        shown.insert(seat_name.to_owned(), clause_text.clone());
    }
    Some(clause_text)
}

/// Duty 8's task union as the Rows seam hands it.
type Union = Arc<BTreeMap<String, Arc<Map<String, Value>>>>;

/// Which owned-row question an [`OwnedCache`] entry answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Owned {
    Seat,
    Pain,
}

/// Bounded per-union lookup cache keyed on a `Weak` pointer to the current `Union` `Arc`: holds zero strong
/// references (never pins a superseded task union in RSS) and is ABA-proof because `upgrade()` succeeds only
/// while the exact original `Arc` allocation is still live.
#[derive(Default)]
struct OwnedCache {
    union: std::sync::Weak<BTreeMap<String, Arc<Map<String, Value>>>>,
    entries: BTreeMap<(Owned, String), Option<(String, String)>>,
    cured_release: Option<(String, u64)>,
    cured_entries: BTreeMap<String, bool>,
}

impl OwnedCache {
    fn ensure_union(&mut self, rows: &Union) {
        if !self.union.upgrade().is_some_and(|prev| Arc::ptr_eq(&prev, rows)) {
            self.entries.clear();
            self.cured_entries.clear();
            self.cured_release = None;
            self.union = Arc::downgrade(rows);
        }
    }

    fn lookup(
        &mut self,
        rows: &Union,
        kind: Owned,
        key: &str,
        compute: impl FnOnce() -> Option<(String, String)>,
    ) -> Option<(String, String)> {
        self.ensure_union(rows);
        let cache_key = (kind, key.to_owned());
        if let Some(hit) = self.entries.get(&cache_key) {
            return hit.clone();
        }
        let res = compute();
        if self.entries.len() < OWNED_CACHE_CAP {
            self.entries.insert(cache_key, res.clone());
        }
        res
    }

    fn lookup_cured(
        &mut self,
        rows: &Union,
        slug: &str,
        rel_commit: &str,
        rel_at: f64,
        compute: impl FnOnce() -> Option<(String, f64)>,
    ) -> Option<(String, f64)> {
        self.ensure_union(rows);
        let rel_bits = if rel_at == 0.0 { 0.0_f64.to_bits() } else { rel_at.to_bits() };
        let rel_key = (rel_commit.to_owned(), rel_bits);
        if self.cured_release.as_ref() != Some(&rel_key) {
            self.cured_entries.clear();
            self.cured_release = Some(rel_key);
        }
        if let Some(&is_cured) = self.cured_entries.get(slug) {
            return is_cured.then(|| (rel_commit.to_owned(), rel_at));
        }
        let res = compute();
        if self.cured_entries.len() < OWNED_CACHE_CAP {
            self.cured_entries.insert(slug.to_owned(), res.is_some());
        }
        res
    }
}

struct Shared {
    global: PathBuf,
    state_root: PathBuf,
    chat_dir: Option<PathBuf>,
    seams: Seams,
    state: Mutex<MoodState>,
    cache: Mutex<MoodCache>,
    owned_cache: Mutex<OwnedCache>,
    friction_cache: Mutex<FrictionCache>,
    asked_cures: Mutex<BTreeSet<String>>,
    last_shown: Mutex<BTreeMap<String, String>>,
    /// Held over one read and write of [`ROUTES`].
    routes: Mutex<()>,
    /// When the rooms were last read for self-checks, and each seat's newest one ([`Shared::said_itself`]).
    selfchecks: Mutex<SelfCheckCache>,
}

const SELFCHECK_CACHE_MAX_FILES: usize = 512;
const SELFCHECK_TAIL_BYTES: u64 = 1 << 20;
const SELFCHECK_PROOF_BYTES: usize = 64;

struct SelfCheckFile {
    stamp: FileStamp,
    offset: u64,
    proof: Vec<u8>,
    last_seen: BTreeMap<String, f64>,
    tick: u64,
}

#[derive(Default)]
struct SelfCheckCache {
    last_scan: Option<f64>,
    seen: BTreeMap<String, f64>,
    files: BTreeMap<PathBuf, SelfCheckFile>,
    tick: u64,
}

fn scan_selfcheck_lines(bytes: &[u8], out: &mut BTreeMap<String, f64>) {
    for line in String::from_utf8_lossy(bytes).lines().filter(|l| l.contains("self-check")) {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(from), Some(text)) = (row["from"].as_str(), row["text"].as_str()) else { continue };
        let Some(at) = row["ts"].as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339) else { continue };
        if is_selfcheck(text) {
            let last = out.entry(from.to_lowercase()).or_insert(0.0);
            *last = last.max(at.as_unix_f64());
        }
    }
}

fn selfcheck_tail_proof(bytes: &[u8]) -> Vec<u8> {
    let keep = SELFCHECK_PROOF_BYTES.min(bytes.len());
    bytes[bytes.len() - keep..].to_vec()
}

/// Update one active room's self-check cache entry using settled-stamp hits (0 B read) and
/// proof-verified O(delta) append reads, failing closed on symlink/non-regular/unreadable files.
fn refresh_selfcheck_room(cache: &mut SelfCheckCache, path: &Path) -> Option<BTreeMap<String, f64>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Some((before_stamp, settled)) = fleetd_infra::filecache::settled_file(path) else {
        cache.files.remove(path);
        return None;
    };
    if settled {
        if let Some(entry) = cache.files.get_mut(path) {
            if entry.stamp == before_stamp {
                cache.tick = cache.tick.wrapping_add(1);
                entry.tick = cache.tick;
                return Some(entry.last_seen.clone());
            }
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    // fail-open-allow: a room that cannot be opened fails closed for self-check suppression (returns None so seat is still checked)
    let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        cache.files.remove(path);
        return None;
    };
    let Ok(meta) = file.metadata() else {
        cache.files.remove(path);
        return None;
    };
    if !meta.is_file() {
        cache.files.remove(path);
        return None;
    }
    let fstamp = FileStamp::from_meta(&meta);
    let flen = meta.len();

    let prev = cache.files.get(path).filter(|e| {
        e.stamp.dev == fstamp.dev && e.stamp.ino == fstamp.ino && e.offset > 0 && !e.proof.is_empty()
    });
    if let Some(entry) = prev {
        let proof_len = entry.proof.len();
        let can_verify = entry.offset >= proof_len as u64
            && flen >= entry.offset
            && flen.saturating_sub(entry.offset) <= SELFCHECK_TAIL_BYTES;
        if can_verify {
            let probe_start = entry.offset - proof_len as u64;
            let need = (flen - probe_start) as usize;
            let mut buf = vec![0u8; need];
            if file.seek(SeekFrom::Start(probe_start)).is_ok()
                && file.read_exact(&mut buf).is_ok()
                && buf[..proof_len] == entry.proof[..]
            {
                let delta = &buf[proof_len..];
                let mut seen = entry.last_seen.clone();
                if !delta.is_empty() {
                    scan_selfcheck_lines(delta, &mut seen);
                }
                let complete = delta.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                let new_offset = entry.offset + complete as u64;
                let new_proof = if complete > 0 {
                    selfcheck_tail_proof(&buf[..proof_len + complete])
                } else {
                    entry.proof.clone()
                };
                if fleetd_infra::filecache::settled_file(path).is_some_and(|(s, _)| s == fstamp) {
                    cache.tick = cache.tick.wrapping_add(1);
                    let tick = cache.tick;
                    cache.files.insert(
                        path.to_path_buf(),
                        SelfCheckFile { stamp: fstamp, offset: new_offset, proof: new_proof, last_seen: seen.clone(), tick },
                    );
                }
                return Some(seen);
            }
        }
    }

    let start = flen.saturating_sub(SELFCHECK_TAIL_BYTES);
    let len = (flen - start) as usize;
    let mut buf = vec![0u8; len];
    if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf).is_err() {
        cache.files.remove(path);
        return None;
    }
    let slice = if start > 0 {
        match buf.iter().position(|b| *b == b'\n') {
            Some(nl) => &buf[nl + 1..],
            None => &[],
        }
    } else {
        &buf[..]
    };
    let mut seen = BTreeMap::new();
    scan_selfcheck_lines(slice, &mut seen);
    let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let new_offset = start + complete as u64;
    let new_proof = if complete > 0 { selfcheck_tail_proof(&buf[..complete]) } else { Vec::new() };
    if fleetd_infra::filecache::settled_file(path).is_some_and(|(s, _)| s == fstamp) {
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.files.insert(
            path.to_path_buf(),
            SelfCheckFile { stamp: fstamp, offset: new_offset, proof: new_proof, last_seen: seen.clone(), tick },
        );
        while cache.files.len() > SELFCHECK_CACHE_MAX_FILES {
            let Some(oldest) = cache.files.iter().min_by_key(|(_, e)| e.tick).map(|(p, _)| p.clone()) else {
                break;
            };
            cache.files.remove(&oldest);
        }
    }
    Some(seen)
}

/// Whether a chat row's own words, past its leading @names and [TAG]s, open a seat's self-check.
fn is_selfcheck(text: &str) -> bool {
    let mut rest = text.trim_start();
    loop {
        if rest.starts_with("[self-check]") || rest.starts_with("self-check") {
            return true;
        }
        let end = if rest.starts_with('@') { rest.find(char::is_whitespace) } else if rest.starts_with('[') { rest.find(']').map(|e| e + 1) } else { None };
        let Some(end) = end else { return false };
        rest = rest[end..].trim_start();
    }
}

impl Shared {
    /// The shared state `mount` and the sub tests build alike: every cache cold, the routes lock free.
    fn new(global: &Path, state_root: &Path, chat_dir: Option<&Path>, seams: Seams) -> Shared {
        Shared {
            global: global.to_path_buf(),
            state_root: state_root.to_path_buf(),
            chat_dir: chat_dir.map(Path::to_path_buf),
            selfchecks: Mutex::new(SelfCheckCache::default()),
            seams,
            state: Mutex::new(MoodState::default()),
            cache: Mutex::new(MoodCache::default()),
            owned_cache: Mutex::new(OwnedCache::default()),
            friction_cache: Mutex::new(FrictionCache::default()),
            asked_cures: Mutex::new(BTreeSet::new()),
            last_shown: Mutex::new(BTreeMap::new()),
            routes: Mutex::new(()),
        }
    }

    fn route(&self, kind: &str, name: &str, words: &str, at: f64, to: &Result<String, String>, body: &str) -> Result<(), String> {
        let (Ok(to), Some(tell)) = (to, &self.seams.tell) else { return Ok(()) };
        let _held = hold(&self.routes);
        let who = if kind == "pain" { format!("pain:{name}") } else { name.to_owned() };
        let mut rows = read_rows(&self.global, ROUTES);
        if rows.get(&who).and_then(|r| r["words"].as_str()) == Some(words) {
            return Ok(());
        }
        let ms = (at * 1000.0) as i64;
        tell(to, &format!("[ACT] @{to} seat mood: {body}"), &format!("mood/{kind}/{name}/{ms}"))?;
        rows.insert(who, json!({"words": words, "at_ms": ms, "to": to}));
        write_rows(&self.global, ROUTES, &rows)
    }

    /// Tell the seat, once per row, which row and owner has what it reported.
    fn reply(&self, seat: &str, id: &str, owner: &str) -> Result<(), String> {
        let Some(tell) = self.seams.tell.as_ref().filter(|_| owner != seat && on(&self.seams.setting, "alive.mood")) else { return Ok(()) };
        let _held = hold(&self.routes);
        let mut rows = read_rows(&self.global, ROUTES);
        let Some(entry) = rows.get_mut(seat).filter(|r| r["row"] != id) else { return Ok(()) };
        let words = entry["words"].as_str().unwrap_or_default();
        tell(seat, &format!("[FYI] @{seat} what you reported ({words}) has an owner: {id} (@{owner})"),
             &format!("mood/reply/{seat}/{}/{id}/{owner}", entry["at_ms"]))?;
        entry["row"] = json!(id);
        write_rows(&self.global, ROUTES, &rows)
    }

    /// Drop the routes of what no longer stands, so the same words met again are news.
    fn forget_routes(&self, st: &MoodState) -> Result<(), String> {
        let _held = hold(&self.routes);
        let mut rows = read_rows(&self.global, ROUTES);
        let before = rows.len();
        rows.retain(|who, _| match who.strip_prefix("pain:") {
            Some(slug) => st.pain_seats.contains_key(slug),
            // What a row was routed with outlives the report: without it an old row would own the seat's next blocker.
            None => who.starts_with(ROW_WORDS) || st.flagged.iter().any(|f| f.seat == *who) || st.low_ratings.iter().any(|l| l.seat == *who),
        });
        if rows.len() == before { Ok(()) } else { write_rows(&self.global, ROUTES, &rows) }
    }

    /// Who hears a seat's report: the owner of the row that already has it when that owner is another seat with a record
    /// (never a person), else the obligation's own owner.
    fn hearer(&self, found: &Result<Option<(String, String)>, String>, seat: &str, lead: &Result<String, String>) -> Result<String, String> {
        match found {
            Ok(Some((_, o))) if o != seat && matches!(crate::record::record_read(&self.state_root, o), Ok(Some(_))) => Ok(o.clone()),
            _ => lead.clone(),
        }
    }

    fn refresh(&self, now: f64) -> MoodState {
        let st = {
            let mut cache = hold(&self.cache);
            refresh_with_cache(&self.global, Some(&self.state_root), &self.seams.setting, now, &mut cache)
        };
        *hold(&self.state) = st.clone();
        st
    }

    fn owned_seat(&self, rows: &Union, seat: &str) -> Option<(String, String)> {
        hold(&self.owned_cache).lookup(rows, Owned::Seat, seat, || owned_for_seat(rows, seat))
    }

    /// The seat's ref row for this report.
    fn owned_seat_for(&self, rows: &Union, seat: &str, blocker: Option<&str>) -> Option<(String, String)> {
        let first = self.owned_seat(rows, seat)?;
        let Some(words) = blocker else { return Some(first) };
        let _held = hold(&self.routes);
        let mut kept = read_rows(&self.global, ROUTES);
        let other = |id: &str| {
            kept.get(&format!("{ROW_WORDS}{id}")).or_else(|| kept.get(seat).filter(|r| r["row"] == id))
                .and_then(|r| r["words"].as_str()).is_some_and(|w| w != words)
        };
        let found = if other(&first.0) { owned_for_seat_where(rows, seat, |id| !other(id))? } else { first };
        let key = format!("{ROW_WORDS}{}", found.0);
        if !kept.contains_key(&key) {
            kept.insert(key, json!({"words": words}));
            // Unwritten, the row is owned as before; `route` reports the same file's failures.
            let _ = write_rows(&self.global, ROUTES, &kept);
        }
        Some(found)
    }

    /// The blocker `seat` reports now, else the one its obligation opened with: an obligation still open is not opened
    /// again for the next blocker, so what it opened with may be old.
    fn blocker_now(&self, seat: &str, now: f64, then: Option<&str>) -> Option<String> {
        self.seat_report_state(seat, now).and_then(|(r, _)| r.blocker).or_else(|| then.map(str::to_owned))
    }

    /// The row that owns a seat's own mood obligation (`mood-low`, `mood-blocker`): one on the seat, else one on a
    /// pain its check-in names.
    fn owned_mood(&self, rows: &Union, seat: &str, blocker: Option<&str>, pains: &[String]) -> Option<(String, String)> {
        self.owned_seat_for(rows, seat, blocker).or_else(|| {
            let record = crate::record::record_read(&self.state_root, seat).ok().flatten();
            let project = record.as_ref().and_then(|r| r.get("project")).and_then(Value::as_str).filter(|p| !p.is_empty());
            pains.iter().find_map(|p| {
                hold(&self.owned_cache).lookup(rows, Owned::Pain, &format!("{}\u{1}{p}", project.unwrap_or_default()),
                                               || owned_for_pain_in(rows, p, project))
            })
        })
    }

    fn owned_pain_for(&self, rows: &Union, slug: &str, seats: &[String]) -> Option<(String, String)> {
        let mut projects = BTreeSet::new();
        let mut unscoped = false;
        for seat in seats {
            let record = crate::record::record_read(&self.state_root, seat).ok().flatten();
            match record.as_ref().and_then(|r| r.get("project")).and_then(Value::as_str).filter(|p| !p.is_empty()) {
                Some(p) => { projects.insert(p.to_owned()); }
                None => unscoped = true,
            }
        }
        let mut scopes: Vec<Option<&str>> = projects.iter().map(|p| Some(p.as_str())).collect();
        if unscoped {
            scopes.push(None);
        }
        for project in scopes {
            let found = hold(&self.owned_cache).lookup(rows, Owned::Pain,
                &format!("{}\u{1}{slug}", project.unwrap_or_default()),
                || owned_for_pain_in(rows, slug, project));
            if found.is_some() {
                return found;
            }
        }
        None
    }

    fn cured_in_live_release(&self, rows: &Union, slug: &str, rel_commit: &str, rel_at: f64) -> Option<(String, f64)> {
        hold(&self.owned_cache).lookup_cured(rows, slug, rel_commit, rel_at, || {
            cured_in_live_release(rows, slug, rel_commit, rel_at)
        })
    }

    /// The seat's latest check-in report and whether it is stale, with no `read_dir` over unrelated seats: a report
    /// older than `mood.fresh_s` is fresh while a measured reading inside the bound stands in for it.
    fn seat_report_state(&self, seat: &str, now: f64) -> Option<(Report, bool)> {
        let s = &self.seams.setting;
        let fresh_s = num(s, "mood.fresh_s", 86_400.0);
        let levels = measured_levels(&words(s, "mood.measured_levels"));
        let state_dir = self.global.join(".state");
        let mdir = state_dir.join("seat-mood");
        let mut cache = hold(&self.cache);
        let history = cache.checkins(&state_dir);
        let own = cache.own_report_direct(&mdir, seat);
        let (report, _) = combine_latest(own, seat, &history)?;
        let mut stale = (now - report.at).max(0.0) > fresh_s;
        if stale {
            let meas = cache
                .raw_measured_direct(&mdir, seat)
                .and_then(|m| levels.get(&m.state).map(|&mlvl| (m.state, mlvl, m.at)));
            if meas.is_some_and(|m| (now - m.2).max(0.0) <= fresh_s) {
                stale = false;
            }
        }
        Some((report, stale))
    }

    /// Targeted single-seat active check-in lookup (no `read_dir` over unrelated seats).
    /// Whose `fleet expert who agents` says agents are: the first helper an unhappy seat gets.
    fn keeper_of_agents(&self, now: f64) -> Option<String> {
        let fold = &self.seams.setting;
        let setting = |key: &str| { let v = fold(key); (!v.is_null()).then_some(v) };
        let realms = crate::realms::Realms { global: &self.global, state_root: &self.state_root,
            chat_dir: self.chat_dir.as_deref(), setting: &setting, now };
        match realms.keeper(&realms.claims(), "agents", None) {
            crate::realms::Keeper::One { seat, .. } => Some(seat),
            _ => None,
        }
    }

    fn seat_is_low(&self, seat: &str, now: f64) -> bool {
        let unhappy: BTreeSet<String> = words(&self.seams.setting, "mood.unhappy_words").into_iter().collect();
        let low_bar = num(&self.seams.setting, "mood.obligation_low_rating", LOW_RATING) as i64;
        if held_aside(&self.global, seat, now) {
            return false;
        }
        let state_dir = self.global.join(".state");
        let latest = self.seat_report_state(seat, now).map(|(r, _)| r);
        latest.and_then(|r| verdict_of(&r, &unhappy)).or_else(|| verdicts(&state_dir, &unhappy).remove(seat))
            .is_some_and(|v| v.low(low_bar, &unhappy))
    }

    fn seat_is_flagged(&self, seat: &str, now: f64) -> bool {
        let s = &self.seams.setting;
        self.seat_report_state(seat, now).is_some_and(|(r, _)| {
            (r.blocker.is_some() || !extract_pains(&r, &words(s, "mood.known_pains")).is_empty())
                && blocker_current(&self.global, s, seat, r.at, now, num(s, "mood.fresh_s", 86_400.0))
        })
    }

    /// Whether `seat` posted a self-check in a room within `mood.selfcheck_answers_s`: it says how the seat is, so its mood
    /// asks count as answered. The rooms are read at most once a minute, only for a seat that would be reported; settled
    /// rooms serve from `SelfCheckCache` (0 B read) and appended rooms read O(delta) bytes; a room that does not read
    /// answers nothing, so the seat is reported.
    fn said_itself(&self, seat: &str, now: f64) -> bool {
        let span = num(&self.seams.setting, "mood.selfcheck_answers_s", 7200.0);
        let Some(dir) = self.chat_dir.as_deref().filter(|_| span > 0.0) else { return false };
        let mut held = hold(&self.selfchecks);
        if held.last_scan.is_none_or(|at| (now - at).abs() >= 60.0) {
            let mut active = Vec::new();
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let quiet = entry.metadata().ok().and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_none_or(|t| now - t.as_secs_f64() > span);
                if quiet || path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                active.push(path);
            }
            let active_set: BTreeSet<&PathBuf> = active.iter().collect();
            held.files.retain(|p, _| active_set.contains(p));
            let mut seen: BTreeMap<String, f64> = BTreeMap::new();
            for path in &active {
                if let Some(room_seen) = refresh_selfcheck_room(&mut held, path) {
                    for (who, ts) in room_seen {
                        let last = seen.entry(who).or_insert(0.0);
                        *last = last.max(ts);
                    }
                }
            }
            held.seen = seen;
            held.last_scan = Some(now);
        }
        held.seen.get(&seat.to_lowercase()).is_some_and(|at| now - at <= span)
    }

    fn cannot_answer(&self, seat: &str, now: f64) -> bool {
        ordered_hold(self, seat, now)
            || matches!(
                crate::record::record_read(&self.state_root, seat),
                Ok(Some(rec)) if crate::record::is_test_seat(&rec)
                    || crate::duty::proven_ended(Path::new("/proc"), &rec)
            )
    }

    fn seat_is_ask_stale(&self, seat: &str, now: f64) -> bool {
        if self.cannot_answer(seat, now) { return false; }
        let s = &self.seams.setting;
        // A seat whose `inject.seat_keeps` word holds no mood is not asked, so an ask it was marked with is not owed.
        if fleetd_infra::seatkeeps::drops(words(s, fleetd_infra::seatkeeps::KEY).iter().map(String::as_str), seat, "mood") { return false; }
        let stale_s = num(s, "mood.checkin_stale_s", 43_200.0);
        let ask_bar = num(s, "mood.obligation_unanswered_asks", 2.0).max(1.0) as usize;
        let levels = measured_levels(&words(s, "mood.measured_levels"));
        let state_dir = self.global.join(".state");
        let mdir = state_dir.join("seat-mood");
        let mut cache = hold(&self.cache);
        let live = cache
            .raw_measured_direct(&mdir, seat)
            .and_then(|m| levels.get(&m.state).map(|_| m))
            .is_some_and(|m| now - m.at <= stale_s);
        if !live {
            return false;
        }
        let working = cache
            .raw_measured_direct(&mdir, seat)
            .is_some_and(|m| measured_working_reading(s, m.cause.as_deref(), m.at, now));
        if working {
            return false;
        }
        let history = cache.checkins(&state_dir);
        let own = cache.own_report_direct(&mdir, seat);
        let entry = combine_latest(own, seat, &history);
        let checkin_at = real_checkin_at(entry.as_ref(), seat, &history);
        if !checkin_at.is_none_or(|c| now - c > stale_s) {
            return false;
        }
        let asks = cache.asked_times(&mdir, None, seat);
        let unanswered = asks.iter().filter(|a| checkin_at.is_none_or(|c| **a > c)).count();
        drop(cache);
        unanswered >= ask_bar && !self.said_itself(seat, now)
    }

    /// Whether `seat` checked in after the check-in its asks went unanswered since (0: it had none).
    fn checked_in_since(&self, seat: &str, occasion: f64) -> bool {
        let state_dir = self.global.join(".state");
        let mut cache = hold(&self.cache);
        let history = cache.checkins(&state_dir);
        let own = cache.own_report_direct(&state_dir.join("seat-mood"), seat);
        real_checkin_at(combine_latest(own, seat, &history).as_ref(), seat, &history).is_some_and(|at| at > occasion)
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

    fn ask_lead(&self, seat: &str, now: f64) -> Option<String> {
        self.seat_lead(seat, now).ok().flatten()
    }

    /// [`Self::ask_lead`] with its reasons: Ok(None) when no seat record reads, Err when the record reads and no
    /// candidate other than the seat stands.
    fn seat_lead(&self, seat: &str, now: f64) -> Result<Option<String>, String> {
        let record = match crate::record::record_read(&self.state_root, seat) {
            Ok(Some(record)) => record,
            Ok(None) | Err(_) => return Ok(None),
        };
        let fold = &self.seams.setting;
        let setting = |key: &str| { let v = fold(key); (!v.is_null()).then_some(v) };
        crate::lead::candidates(&self.global, self.chat_dir.as_deref(), &record, &setting, now)
            .into_iter()
            .find(|c| !c.eq_ignore_ascii_case(seat))
            .map(Some)
            .ok_or_else(|| format!("mood.lead_seat is empty, @{seat}'s project names no live lead but itself, \
                                    and seats.integrator_seat names no live seat"))
    }

    /// Who owns a mood obligation about `seat`: `mood.lead_seat` when set, else the seat's own lead
    /// ([`Self::seat_lead`]); a seat with no record falls to [`fleet_owner`]. Err says why nobody does.
    fn seat_owner(&self, seat: &str, now: f64) -> Result<String, String> {
        let s = &self.seams.setting;
        if let Some(lead) = lead_seat(s) {
            return Ok(lead);
        }
        match self.seat_lead(seat, now)? {
            Some(lead) => Ok(lead),
            None => fleet_owner(s).map_err(|why| format!("@{seat} has no seat record to find its project's lead, and {why}")),
        }
    }
}

struct Sub {
    shared: Arc<Shared>,
    opener: Opener,
    last_key: Option<String>,
}

struct KeyContext {
    key: String,
    rel: Option<Option<(String, f64)>>,
    rows: Option<Result<Union, String>>,
}

impl Sub {
    /// Open a seat's own mood obligation.
    fn open_for(&self, ob: Obligation, found: &Result<Option<(String, String)>, String>) -> Result<bool, String> {
        if matches!(found, Ok(None)) { self.opener.obligate_over_discharged(ob) } else { self.opener.obligate(ob) }
    }

    fn key_with_context(&self, st: &MoodState) -> KeyContext {
        let n = num(&self.shared.seams.setting, "mood.obligation_seats", 3.0) as usize;
        let pains: Vec<(String, usize)> = st.pain_seats.iter().filter(|(_, v)| v.len() >= n).map(|(k, v)| (k.clone(), v.len())).collect();
        let mut lows: Vec<(String, i64)> = st.low_ratings.iter().map(|l| (l.seat.clone(), l.rating)).collect();
        lows.sort();
        let mut flagged: Vec<(String, Vec<String>, Option<String>)> = st.flagged.iter()
            .map(|f| (f.seat.clone(), f.pains.clone(), f.blocker.clone().or_else(|| f.why.clone()))).collect();
        flagged.sort();
        let mut asks: Vec<(String, usize, i64)> = st.ask_stale.iter().map(|a| (a.seat.clone(), a.unanswered, occasion_ms(a.occasion))).collect();
        asks.sort();
        let mut cured: Vec<(String, String)> = Vec::new();
        let mut rel_opt: Option<Option<(String, f64)>> = None;
        let mut rows_opt: Option<Result<Union, String>> = None;
        if !st.pain_seats.is_empty() {
            let rel = live_release(&self.shared.global, &self.shared.seams.setting);
            if let Some((rel_commit, rel_at)) = &rel {
                let rows = self.shared.rows();
                if let Ok(rows_ref) = &rows {
                    for slug in st.pain_seats.keys() {
                        if let Some((commit, _)) = self.shared.cured_in_live_release(rows_ref, slug, rel_commit, *rel_at) {
                            cured.push((slug.clone(), commit));
                        }
                    }
                }
                rows_opt = Some(rows);
            }
            rel_opt = Some(rel);
        }
        cured.sort();
        KeyContext {
            key: format!("{pains:?}|{lows:?}|{flagged:?}|{asks:?}|{cured:?}|{}", on(&self.shared.seams.setting, "alive.mood")),
            rel: rel_opt,
            rows: rows_opt,
        }
    }

    #[cfg(test)]
    fn key(&self, st: &MoodState) -> String {
        self.key_with_context(st).key
    }

    #[cfg(test)]
    fn fire(&self, st: &MoodState, now: f64, at: std::time::SystemTime) -> Vec<String> {
        self.fire_with_context(st, now, at, None, None)
    }

    fn fire_with_context(
        &self,
        st: &MoodState,
        now: f64,
        at: std::time::SystemTime,
        prefetched_rel: Option<Option<(String, f64)>>,
        prefetched_rows: Option<Result<Union, String>>,
    ) -> Vec<String> {
        let s = &self.shared.seams.setting;
        let fleet = fleet_owner(s);
        let n = num(s, "mood.obligation_seats", 3.0) as usize;
        let mut failed = Vec::new();
        let keeper = (!st.low_ratings.is_empty())
            .then(|| self.shared.keeper_of_agents(now))
            .flatten();
        let low_seats: BTreeSet<&str> = st.low_ratings.iter().map(|l| l.seat.as_str()).collect();
        let has_pains_bar = st.pain_seats.values().any(|v| v.len() >= n);
        let has_flagged = st.flagged.iter().any(|f| !low_seats.contains(f.seat.as_str()));
        let rel = if !st.pain_seats.is_empty() && self.shared.seams.tell.is_some() {
            prefetched_rel.unwrap_or_else(|| live_release(&self.shared.global, s))
        } else {
            None
        };
        let need_rows = has_pains_bar || !st.low_ratings.is_empty() || has_flagged || rel.is_some();
        let rows = if need_rows {
            Some(prefetched_rows.unwrap_or_else(|| self.shared.rows()))
        } else {
            None
        };
        let mood_inputs = || vec![Input::File(self.shared.global.join(".state").join("seat-mood.jsonl")),
                                  Input::Dir(self.shared.global.join(".state").join("seat-mood"))];
        let deadline = at + Duration::from_secs(86_400);
        // The tell goes to the obligation's owner; an unowned obligation tells nobody and its why says so.
        if let Err(e) = self.shared.forget_routes(st) {
            failed.push(format!("{ROUTES}: {e}"));
        }
        let owner_name = |owner: &Result<String, String>| owner.clone().unwrap_or_else(|_| "unowned".into());
        let unowned_why = |owner: &Result<String, String>| owner.as_ref().err().map(|why| format!("; unowned: {why}")).unwrap_or_default();
        let unowned_hint = |found: &Result<Option<(String, String)>, String>, seat: &str| {
            if matches!(found, Ok(None)) { format!(" (a row with --ref mood:{seat} owns it)") } else { String::new() }
        };
        for (slug, seats) in st.pain_seats.iter().filter(|(_, v)| v.len() >= n) {
            let found = match rows.as_ref() {
                Some(Ok(r)) => Ok(self.shared.owned_pain_for(r, slug, seats)),
                Some(Err(e)) => Err(e.clone()),
                None => Err("no task union is bound here".into()),
            };
            let info = self.shared.owned_info(found);
            let mut sorted = seats.clone();
            sorted.sort();
            let why = format!("pain:{slug} named by {} seats ({}); {info}{}", seats.len(), sorted.join(", "), unowned_why(&fleet));
            let (shared, slug_d) = (Arc::clone(&self.shared), slug.clone());
            let ob = Obligation {
                id: format!("{PREFIX_PAIN}{slug}"), owner: owner_name(&fleet), deadline,
                remedy: REMEDY.into(), args: json!({"slug": slug, "seats": seats, "lead": fleet.as_ref().ok()}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: mood_inputs(),
                discharge: Box::new(move |t| {
                    let st = shared.refresh(crate::bodies::epoch(t));
                    let seats = st.pain_seats.get(&slug_d).map(Vec::as_slice).unwrap_or(&[]);
                    if let Ok(Some((id, owner))) = shared.rows().map(|r| shared.owned_pain_for(&r, &slug_d, seats)) {
                        return Ok(Some(format!("owned row exists: {id} (@{owner})")));
                    }
                    let cur = seats.len();
                    Ok((cur < n).then(|| format!("fewer than {n} seats name pain:{slug_d} ({cur} seats)")))
                }),
            };
            let body = format!("pain:{slug} named by {} seats ({}); {info}. Obligation {PREFIX_PAIN}{slug}", seats.len(), sorted.join(", "));
            if let Err(e) = self.opener.obligate(ob).and_then(|_| self.shared.route("pain", slug, slug, now, &fleet, &body)) {
                failed.push(format!("{PREFIX_PAIN}{slug}: {e}"));
            }
        }
        for low in &st.low_ratings {
            let found = match rows.as_ref() {
                Some(Ok(r)) => Ok(self.shared.owned_mood(r, &low.seat, low.blocker.as_deref(), &low.pains)),
                Some(Err(e)) => Err(e.clone()),
                None => Err("no task union is bound here".into()),
            };
            let info = format!("{}{}", self.shared.owned_info(found.clone()), unowned_hint(&found, &low.seat));
            let reason = low.blocker.clone().or_else(|| low.why.clone()).unwrap_or_else(|| "no reason".into());
            // The keeper of agents helps first; a keeper is never its own helper, and with none the seat's lead is.
            let lead = self.shared.seat_owner(&low.seat, now);
            let owner = keeper.clone().filter(|k| !k.eq_ignore_ascii_case(&low.seat)).map_or_else(|| lead.clone(), Ok);
            let to = self.shared.hearer(&found, &low.seat, &owner);
            let why = format!("@{} rated {}/5 ({reason}); {info}{}", low.seat, low.rating, unowned_why(&owner));
            let (shared, seat_d) = (Arc::clone(&self.shared), low.seat.clone());
            let ob = Obligation {
                id: format!("{PREFIX_LOW}{}", low.seat), owner: owner_name(&owner),
                deadline: at + Duration::from_secs(HELPER_WAIT_S),
                remedy: REMEDY.into(), args: json!({"seat": low.seat, "rating": low.rating, "lead": lead.as_ref().ok()}), why,
                keep_breached: true, revisable: None, inputs: mood_inputs(),
                // Only the seat ends it, by a better rating of its own; a row about it is help under way, not the end.
                discharge: Box::new(move |t| {
                    Ok((!shared.seat_is_low(&seat_d, crate::bodies::epoch(t)))
                        .then(|| format!("@{seat_d} rates itself better, or rests or is retired")))
                }),
            };
            let body = format!("@{} rated {}/5 ({reason}); {info}. Obligation {PREFIX_LOW}{}", low.seat, low.rating, low.seat);
            if let Err(e) = self.open_for(ob, &found).and_then(|_| self.shared.route("low", &low.seat, &reason, low.at, &to, &body)) {
                failed.push(format!("{PREFIX_LOW}{}: {e}", low.seat));
            }
        }
        // A fresh check-in carrying a blocker or a pain slug opens an obligation on the lead even under the N-seat
        // bar and over the low-rating bar (a low rating already has mood-low/<seat>; it is not said twice).
        for f in st.flagged.iter().filter(|f| !low_seats.contains(f.seat.as_str())) {
            let seat_d = f.seat.clone();
            let pains_d = f.pains.clone();
            let owned = match rows.as_ref() {
                Some(Ok(r)) => Ok(self.shared.owned_mood(r, &seat_d, f.blocker.as_deref(), &pains_d)),
                Some(Err(e)) => Err(e.clone()),
                None => Err("no task union is bound here".into()),
            };
            let info = format!("{}{}", self.shared.owned_info(owned.clone()), unowned_hint(&owned, &seat_d));
            let reason = f.blocker.clone().or_else(|| f.why.clone()).unwrap_or_else(|| "no reason".into());
            let pain_txt = if f.pains.is_empty() { String::new() } else { format!("; {}", f.pains.iter().map(|p| format!("pain:{p}")).collect::<Vec<_>>().join(", ")) };
            let owner = self.shared.seat_owner(&f.seat, now);
            let to = self.shared.hearer(&owned, &f.seat, &owner);
            let why = format!("@{} check-in carries a blocker or pain ({reason}{pain_txt}); {info}{}", f.seat, unowned_why(&owner));
            let shared = Arc::clone(&self.shared);
            let blocker_d = f.blocker.clone();
            let ob = Obligation {
                id: format!("{PREFIX_BLOCKER}{}", f.seat), owner: owner_name(&owner), deadline,
                remedy: REMEDY.into(), args: json!({"seat": f.seat, "rating": f.rating, "pains": f.pains, "lead": owner.as_ref().ok()}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: mood_inputs(),
                discharge: Box::new(move |t| {
                    if let Ok(rows) = shared.rows() {
                        let words = shared.blocker_now(&seat_d, crate::bodies::epoch(t), blocker_d.as_deref());
                        if let Some((id, owner)) = shared.owned_mood(&rows, &seat_d, words.as_deref(), &pains_d) {
                            shared.reply(&seat_d, &id, &owner)?;
                            return Ok(Some(format!("owned row exists: {id} (@{owner})")));
                        }
                    }
                    Ok((!shared.seat_is_flagged(&seat_d, crate::bodies::epoch(t)))
                        .then(|| format!("@{seat_d}'s check-in no longer carries a blocker or pain")))
                }),
            };
            let body = format!("@{} check-in carries a blocker or pain ({reason}{pain_txt}); {info}. Obligation {PREFIX_BLOCKER}{}", f.seat, f.seat);
            if let Err(e) = self.open_for(ob, &owned).and_then(|_| self.shared.route("blocker", &f.seat, &reason, f.at, &to, &body)) {
                failed.push(format!("{PREFIX_BLOCKER}{}: {e}", f.seat));
            }
        }
        let ask_stale: Vec<&AskStale> = st.ask_stale.iter().filter(|a| !self.shared.cannot_answer(&a.seat, now)
            && !self.shared.said_itself(&a.seat, now) && !self.shared.checked_in_since(&a.seat, a.occasion)).collect();
        // A reminder about moods is the keeper of agents' to act on, never another project's lead's.
        let ask_keeper = (!ask_stale.is_empty()).then(|| self.shared.keeper_of_agents(now)).flatten();
        let hears_ask = |seat: &str| ask_keeper.clone().filter(|k| !k.eq_ignore_ascii_case(seat));
        for a in &ask_stale {
            let seat_d = a.seat.clone();
            let owner = hears_ask(&a.seat).map_or_else(|| self.shared.seat_owner(&a.seat, now), Ok);
            let why = format!("@{} is live but its mood check-in is stale; asked {} times, no answer{}", a.seat, a.unanswered, unowned_why(&owner));
            let shared = Arc::clone(&self.shared);
            let occasion = occasion_ms(a.occasion);
            let ob_id = format!("{PREFIX_ASK}{}/{}", a.seat, occasion);
            let ob = Obligation {
                id: ob_id.clone(), owner: owner_name(&owner), deadline,
                remedy: REMEDY.into(), args: json!({"seat": a.seat, "unanswered": a.unanswered, "occasion": occasion, "lead": owner.as_ref().ok()}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: vec![Input::Job(PROJECTION.into())],
                discharge: Box::new(move |t| {
                    Ok((!shared.seat_is_ask_stale(&seat_d, crate::bodies::epoch(t)))
                        .then(|| format!("@{seat_d} answered its asks, its check-in is fresh, or it rests or is stopped")))
                }),
            };
            match self.opener.obligate(ob) {
                // One obligation per seat per spell; a later spell is a later occasion and reaches the lead the same
                // way, while the day-keyed ask row below still pages once a day for as long as it stands.
                Ok(true) => if let (Ok(lead), Some(tell)) = (&owner, &self.shared.seams.tell) {
                    let _ = tell(lead, &format!("[ACT] @{lead} seat mood: {why}. Obligation {ob_id}"), &format!("mood/ask/{}/{}", a.seat, occasion));
                },
                Ok(false) => {}
                Err(e) => failed.push(format!("{ob_id}: {e}")),
            }
        }
        let day = day_of(now);
        let mut askrows = read_rows(&self.shared.global, ASKROWS);
        let mut askrows_dirty = false;
        for a in &ask_stale {
            if askrows.get(a.seat.as_str()).and_then(Value::as_str) == Some(day.as_str()) {
                continue;
            }
            let Some(seat_lead) = hears_ask(&a.seat).or_else(|| self.shared.ask_lead(&a.seat, now))
                .or_else(|| self.shared.seat_owner(&a.seat, now).ok()) else { continue };
            let Some(tell) = &self.shared.seams.tell else { continue };
            let facts = ask_facts(&self.shared, &a.seat, now);
            let checkin = st.live.iter().find(|r| r.seat == a.seat)
                .and_then(|r| r.checkin_at).map(|c| format!("; check-in {} ago", ago(now - c)))
                .unwrap_or_default();
            let text = format!("@{} asked {} times for its mood, no answer{checkin}; {facts}. Cure it or say why it stands.",
                               a.seat, a.unanswered);
            let key = format!("mood/askrow/{}/{}", a.seat.to_lowercase(), day);
            if tell(&seat_lead, &format!("[ACT] @{seat_lead} seat mood: {text}"), &key).is_ok() {
                askrows.insert(a.seat.clone(), Value::String(day.clone()));
                askrows_dirty = true;
            }
        }
        if askrows_dirty {
            if let Err(e) = write_rows(&self.shared.global, ASKROWS, &askrows) {
                failed.push(e);
            }
        }
        if let (Some((rel_commit, rel_at)), Some(Ok(rows)), Some(tell)) = (
            rel,
            rows.as_ref(),
            &self.shared.seams.tell,
        ) {
            let tpl_raw = text(s, "mood.recheck_message");
            let tpl = if tpl_raw.is_empty() { DEFAULT_RECHECK_MESSAGE } else { tpl_raw.as_str() };
            for (slug, seats) in &st.pain_seats {
                let Some((commit, _)) = self.shared.cured_in_live_release(rows, slug, &rel_commit, rel_at) else { continue };
                let rel_label: String = if commit.is_empty() {
                    "current".to_owned()
                } else {
                    commit.chars().take(10).collect()
                };
                let msg = tpl.replace("%(slug)s", slug).replace("%(release)s", &rel_label);
                for seat in seats {
                    let dedup = format!("mood-cure/{slug}/{seat}/{rel_label}");
                    let fresh = hold(&self.shared.asked_cures).insert(dedup.clone());
                    if fresh && tell(seat, &format!("[ACT] @{seat} {msg}"), &dedup).is_err() {
                        hold(&self.shared.asked_cures).remove(&dedup);
                    }
                }
            }
        }
        let _ = now;
        failed
    }

    fn run_at(&mut self, now: f64, at: std::time::SystemTime) -> Outcome {
        let st = hold(&self.shared.state).clone();
        let ctx = self.key_with_context(&st);
        if self.last_key.as_deref() == Some(ctx.key.as_str()) {
            return Outcome::Unchanged;
        }
        self.last_key = Some(ctx.key);
        if !on(&self.shared.seams.setting, "alive.mood") {
            return Outcome::Changed;
        }
        let failed = self.fire_with_context(&st, now, at, ctx.rel, ctx.rows);
        if failed.is_empty() {
            return Outcome::Changed;
        }
        // What did not reach its owner is tried again when the projection next moves.
        self.last_key = None;
        Outcome::Failed(failed.join("; "))
    }
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.run_at(crate::bodies::epoch(ctx.now), ctx.now)
    }
}

struct Projection {
    shared: Arc<Shared>,
    last: Option<String>,
}

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(num(&self.shared.seams.setting, "bones.poll_s", 60.0).max(1.0)));
        let st = self.shared.refresh(crate::bodies::epoch(ctx.now));
        // Print EVERY field the subscription's key reads (counts, pain seats, low ratings, flagged seats, unanswered
        // asks): a fold where only an omitted field moved once answered Unchanged and never woke `fire`.
        let rel = live_release(&self.shared.global, &self.shared.seams.setting).map(|(c, _)| c);
        let print = format!("{:?}|{:?}|{:?}|{:?}|{:?}|{rel:?}", st.counts, st.pain_seats, st.low_ratings, st.flagged, st.ask_stale);
        if self.last.as_deref() == Some(print.as_str()) {
            return Outcome::Unchanged;
        }
        self.last = Some(print);
        Outcome::Changed
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let now = crate::bodies::now_epoch();
        let st = self.shared.refresh(now);
        let number = self.shared.number(&st, now);
        if args.iter().any(|a| a == "--json") {
            return Some(vec![number.to_string()]);
        }
        let mut out = lines(&st, now);
        out.extend(number_lines(&number, now));
        Some(out)
    }
}

/// The words a program is called by, from its seat's record.
fn program_of(record: Option<&Map<String, Value>>) -> String {
    let get = |k: &str| record.and_then(|r| r.get(k)).and_then(Value::as_str);
    match (get("harness"), get("provider"), get("cli")) {
        (Some("claude-native"), ..) => "claude".into(),
        (Some("claude-proxy"), Some("local"), _) => "qwen4".into(),
        (Some("vendor-cli"), _, Some(cli)) => cli.into(),
        (Some(_), Some(provider), _) => provider.into(),
        _ => "unknown".into(),
    }
}

impl Shared {
    fn number(&self, st: &MoodState, now: f64) -> Value {
        const WINDOW_S: f64 = 86_400.0;
        let (mut asked, mut answered) = (0u64, 0u64);
        let mut programs: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for (seat, asks) in &st.asked {
            // Answered: a check-in of the seat's own after the ask and before the next one.
            let own: Vec<f64> = st.said.iter()
                .filter(|(row, _)| row.get("seat").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(seat)))
                .map(|(_, at)| *at).collect();
            let n = asks.iter().enumerate()
                .filter(|(i, a)| own.iter().any(|t| *t >= a.floor() && *t <= asks.get(i + 1).copied().unwrap_or(now)))
                .count() as u64;
            let a = asks.len() as u64;
            (asked, answered) = (asked + a, answered + n);
            let record = crate::record::record_read(&self.state_root, seat).ok().flatten();
            let entry = programs.entry(program_of(record.as_ref())).or_default();
            *entry = (entry.0 + a, entry.1 + n);
        }
        let known = words(&self.seams.setting, "mood.known_pains");
        let (mut rated, mut fives) = (0u64, 0u64);
        let mut missing: BTreeMap<String, u64> = BTreeMap::new();
        for (row, _) in &st.said {
            let Some(rating) = row.get("rating").and_then(Value::as_i64) else { continue };
            rated += 1;
            if rating >= 5 {
                fives += 1;
                continue;
            }
            let text = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_owned);
            let report = Report { word: text("word").unwrap_or_default(), rating: Some(rating), blocker: text("blocker"),
                                  why: text("why"), win: None, lane: None, at: 0.0 };
            let pains = extract_pains(&report, &known);
            for cause in if pains.is_empty() { report.blocker.into_iter().collect() } else { pains } {
                *missing.entry(cause).or_default() += 1;
            }
        }
        let mut missing: Vec<(String, u64)> = missing.into_iter().collect();
        missing.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let keeper = self.keeper_of_agents(now);
        let unhappy: Vec<Value> = st.low_ratings.iter().map(|l| {
            let lead = self.seat_owner(&l.seat, now).ok();
            let helper = keeper.clone().filter(|k| !k.eq_ignore_ascii_case(&l.seat)).or_else(|| lead.clone());
            let lead_told_at = (now - l.at >= HELPER_WAIT_S as f64
                && self.rows().ok().and_then(|r| self.owned_mood(&r, &l.seat, None, &[])).is_none())
                .then(|| (l.at + HELPER_WAIT_S as f64).round());
            json!({"seat": l.seat, "rating": l.rating, "reason": l.blocker.clone().or_else(|| l.why.clone()),
                   "since": l.at.round(), "helper": helper, "lead_told_at": lead_told_at})
        }).collect();
        json!({"at": now.round(), "window_s": WINDOW_S, "asked": asked, "answered": answered, "rated": rated, "fives": fives,
               "fives_share": (rated > 0).then(|| (fives as f64 / rated as f64 * 100.0).round() / 100.0),
               "unhappy": unhappy,
               "missing": missing.into_iter().take(5).map(|(cause, count)| json!({"cause": cause, "count": count})).collect::<Vec<_>>(),
               "programs": programs.into_iter().map(|(program, (a, n))| json!({"program": program, "asked": a, "answered": n})).collect::<Vec<_>>()})
    }
}

/// [`Shared::number`] as `fleet q mood` prints it.
fn number_lines(v: &Value, now: f64) -> Vec<String> {
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    let mut out = vec![format!("  last 24 h: asked {}, answered {}; {} of {} ratings were a 5", n("asked"), n("answered"), n("fives"), n("rated"))];
    for u in v["unhappy"].as_array().into_iter().flatten() {
        out.push(format!("  unhappy: @{} ({}/5) for {}, helped by @{}: {}", u["seat"].as_str().unwrap_or("?"), u["rating"],
                         ago(now - u["since"].as_f64().unwrap_or(now)), u["helper"].as_str().unwrap_or("nobody"),
                         u["reason"].as_str().unwrap_or("no reason")));
    }
    let missing = v["missing"].as_array().into_iter().flatten()
        .map(|m| format!("{} ({})", m["cause"].as_str().unwrap_or("?"), m["count"])).collect::<Vec<_>>();
    if !missing.is_empty() {
        out.push(format!("  missing to a 5: {}", missing.join("; ")));
    }
    out
}

fn post(tell: Option<&fleetd_bones::bnw::Tell>, b: &Breach) -> Answer {
    let Some(lead) = b.args.get("lead").and_then(Value::as_str).filter(|l| !l.is_empty()) else {
        return Answer::Done("no lead to tell".into());
    };
    let Some(tell) = tell else { return Answer::Done("post undelivered: no delivery is bound here".into()) };
    let waited = if b.id.starts_with(PREFIX_LOW) { "has no row from its keeper after 30 minutes" } else { "is still unaddressed after 24h" };
    match tell(lead, &format!("[ACT] @{lead} {} {waited}: {}", b.id, b.why), &format!("mood/breach/{}", b.id)) {
        Ok(()) => Answer::Done(format!("posted {lead}")),
        Err(e) => Answer::Done(format!("post undelivered: {e}")),
    }
}

/// Mount `fleet q mood`, the `mood-obligations` subscription and the `mood-wake` remedy over `global`.
/// `state_root` holds the seat records the per-seat lead resolution reads; `chat_dir` the roster its
/// stand-in walk reads.
pub fn mount(bones: &Bones, global: &Path, state_root: &Path, chat_dir: Option<&Path>, seams: Seams) -> Result<(), String> {
    let shared = Arc::new(Shared::new(global, state_root, chat_dir, seams));
    let mood_shared = Arc::clone(&shared);
    bones.bind_pulse_mood(Arc::new(move |seat, now| phrase(&mood_shared, seat, now)));
    let tell = shared.seams.tell.clone();
    let helped = Arc::clone(&shared);
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| {
        // A low rating a row already answers is being helped: the lead is not told.
        let seat = b.id.starts_with(PREFIX_LOW).then(|| b.args.get("seat").and_then(Value::as_str)).flatten();
        match seat.and_then(|seat| helped.rows().ok().and_then(|r| helped.owned_mood(&r, seat, None, &[]))) {
            Some((id, owner)) => Answer::Done(format!("answered by {id} (@{owner})")),
            None => post(tell.as_ref(), b),
        }
    }))?;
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

// -- the daily unanswered-ask row ------------------------------------------------------------------------------------

/// The UTC day (`YYYY-MM-DD`) an epoch falls in — the once-a-day bound of the ask row.
fn day_of(now: f64) -> String {
    let (y, m, d) = fleetd_infra::time::civil_from_days((now / 86_400.0).floor() as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

fn occasion_ms(occasion: f64) -> i64 {
    (occasion * 1000.0) as i64
}

/// Under `<global>/.state`: `{seat: "YYYY-MM-DD"}`, the day each seat last paged its lead.
const ASKROWS: &str = "mood-askrows.json";
/// Under `<global>/.state`: `{seat or pain:<slug>: {words, at_ms, to, row}}`, what stands and whom it was told.
const ROUTES: &str = "mood-routes.json";
/// The [`ROUTES`] keys that keep the blocker words a ref row was first routed with.
const ROW_WORDS: &str = "row:";

fn read_rows(global: &Path, name: &str) -> Map<String, Value> {
    read_json(&global.join(".state").join(name))
        .and_then(|d| d.get("rows").and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

fn write_rows(global: &Path, name: &str, rows: &Map<String, Value>) -> Result<(), String> {
    let dir = global.join(".state");
    let doc = json!({"v": 1, "rows": rows});
    fleetd_infra::fs::create_private_dirs(&dir).map_err(|e| format!("{name}: {e}"))?;
    fleetd_infra::fs::replace_atomic(&dir.join(name), doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map(|_| ()).map_err(|e| format!("{name}: {e}"))
}

fn ask_facts(shared: &Shared, seat: &str, now: f64) -> String {
    let s = &shared.seams.setting;
    let days = num(s, "mood.ask_facts_days", 7.0).max(0.0);
    let since = now - days * 86_400.0;
    let mut bits: Vec<String> = Vec::new();
    match friction_window(&shared.global.join(".state"), seat, days, since, now, s, &shared.friction_cache) {
        Some(f) => {
            bits.push(format!("{} refusals in {}d", f.count, days as i64));
            if let Some((guard, n)) = f.top.first() {
                bits.push(format!("most often refused: {guard}, {n} time{}", if *n == 1 { "" } else { "s" }));
            }
            if f.helpers > 0 {
                bits.push(format!("{} helper refusal{}", f.helpers, if f.helpers == 1 { "" } else { "s" }));
            }
            if let Some(last) = &f.last {
                bits.push(format!("last text: {last}"));
            }
        }
        None => bits.push("friction log unreadable".into()),
    }
    let key = seat.to_lowercase();
    if !seat_ok(&key) {
        bits.push("measured UNKNOWN (bad seat key)".into());
    } else {
        match read_json(&shared.global.join(".state").join("seat-mood").join(format!("{key}{MEASURED}"))) {
            Some(d) => {
                let state = d.get("state").and_then(Value::as_str).unwrap_or("?");
                let at = d.get("at").and_then(Value::as_f64).unwrap_or(now);
                bits.push(format!("measured {state} {} ago", ago(now - at)));
            }
            None => bits.push("measured none".into()),
        }
    }
    if let Ok(Some((reset, hold, _))) = crate::walldoor::Door::new(&shared.global).open_wall_at(seat, now) {
        bits.push(format!("wall-parked ({hold}) until {}", fleetd_infra::time::epoch_ts_f64(reset)));
    }
    match last_land(shared, seat) {
        Some(at) => bits.push(format!("last land {} ago", ago(now - at))),
        None => bits.push("no land on record".into()),
    }
    bits.join("; ")
}

/// What `friction_window` counted for one seat — the verb's refusal fold, not raw ledger lines.
struct FrictionFacts {
    count: usize,
    helpers: usize,
    top: Vec<(String, usize)>,
    /// The newest counted refusal's own words (`why`, else `reason`), bounded for the row.
    last: Option<String>,
}

/// True when `seat` is held by a rest or wall park a HAND ordered — the owner or its lead's word, not a machine's
/// derived wall rest: an unreadable rest holds back too, a standing non-walldoor rest holds back, and an open
/// wall-door entry with a hand `parked_by` holds back.
fn ordered_hold(shared: &Shared, seat: &str, now: f64) -> bool {
    match crate::wake::read::rest_record(&shared.global, seat) {
        crate::wake::Reader::Unknown(_) => return true,
        crate::wake::Reader::Read(rec)
            if !crate::wake::rest::over(&rec, now)
                && !(rec.by == crate::walldoor::BY && rec.role.as_deref() == Some(crate::walldoor::ROLE)) =>
        {
            return true;
        }
        _ => {}
    }
    let Some(held) = crate::walldoor::Door::new(&shared.global).held() else { return false };
    let Some(entry) = crate::walldoor::Door::open_entry(&held, seat) else { return false };
    let end = entry.get("resume_at").and_then(Value::as_f64).or_else(|| entry.get("until").and_then(Value::as_f64));
    if !end.is_some_and(|e| e.is_finite() && e > now) { return false; }
    entry.get("hand").and_then(Value::as_str).is_some()
        || entry.get("parked_by").and_then(Value::as_str)
            .is_some_and(|by| !by.is_empty() && by != crate::walldoor::SENDER && by != crate::walldoor::BY)
}

/// The last refusal's words for the row: `why` first (what the guard said), else `reason`, whitespace
/// folded and cut to ~80 chars.
fn last_text(row: &Value) -> Option<String> {
    let raw = row.get("why").and_then(Value::as_str).filter(|w| !w.trim().is_empty())
        .or_else(|| row.get("reason").and_then(Value::as_str))?;
    let flat: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    Some(if flat.chars().count() > 80 { format!("{}…", flat.chars().take(79).collect::<String>()) } else { flat })
}

/// One refusal row indexed from a friction generation file for fast per-seat window aggregation.
#[derive(Clone)]
struct IndexedRefusal {
    seat_lower: String,
    at: f64,
    guard: String,
    helper: bool,
    last: Option<String>,
}

struct FrictionFileCache {
    stamp: FileStamp,
    bypass_prefix: String,
    excluded: Vec<String>,
    cursor: u64,
    proof: Vec<u8>,
    rows: Arc<Vec<IndexedRefusal>>,
    used: u64,
}

/// Bounded per-generation stat-keyed + incremental-cursor refusal index shared across `mood-obligations`
/// ask-row fires: avoids re-reading ~115 MB of rotated `friction.jsonl.YYYY-MM-DD` files per seat and tails
/// only newly appended bytes of live `friction.jsonl`.
#[derive(Default)]
struct FrictionCache {
    files: BTreeMap<PathBuf, FrictionFileCache>,
    clock: u64,
}

enum FrictionLookup {
    Exact(Arc<Vec<IndexedRefusal>>),
    Append {
        dev: u64,
        ino: u64,
        cursor: u64,
        proof: Vec<u8>,
        rows: Arc<Vec<IndexedRefusal>>,
    },
}

impl FrictionCache {
    fn lookup(
        &mut self,
        path: &Path,
        before: Option<(FileStamp, bool)>,
        bypass_prefix: &str,
        excluded: &[String],
    ) -> Option<FrictionLookup> {
        let (stamp, settled) = before?;
        self.clock += 1;
        let clock = self.clock;
        let entry = self.files.get_mut(path)?;
        if entry.bypass_prefix != bypass_prefix || entry.excluded.as_slice() != excluded {
            return None;
        }
        entry.used = clock;
        if settled && entry.stamp == stamp {
            return Some(FrictionLookup::Exact(Arc::clone(&entry.rows)));
        }
        if entry.cursor > 0 && entry.stamp.dev == stamp.dev && entry.stamp.ino == stamp.ino && stamp.len > entry.cursor {
            return Some(FrictionLookup::Append {
                dev: entry.stamp.dev,
                ino: entry.stamp.ino,
                cursor: entry.cursor,
                proof: entry.proof.clone(),
                rows: Arc::clone(&entry.rows),
            });
        }
        None
    }

    fn put(&mut self, path: PathBuf, mut entry: FrictionFileCache) {
        self.clock += 1;
        entry.used = self.clock;
        self.files.insert(path, entry);
        while self.files.len() > FRICTION_CACHE_CAP {
            let Some(oldest) = self.files.iter().min_by_key(|(_, e)| e.used).map(|(p, _)| p.clone()) else {
                break;
            };
            self.files.remove(&oldest);
        }
    }

    fn evict(&mut self, path: &Path) {
        self.files.remove(path);
    }
}

/// Lossless fast-skip for flat JSONL rows ending in a top-level `"kind":"<non-refusal>"` field (~98% of
/// live `friction.jsonl*` rows are `"kind":"rewrite"`). Any line containing a nested `{` or non-canonical
/// spacing falls through to full JSON decoding.
fn is_obvious_non_refusal_line(raw: &[u8]) -> bool {
    const MIN_LINE_BYTES: usize = 16;
    const OPEN_BRACE: &[u8] = b"{";
    let mut end = raw.len();
    while end > 0 && matches!(raw[end - 1], b'\n' | b'\r' | b' ' | b'\t') {
        end -= 1;
    }
    let line = &raw[..end];
    if line.len() < MIN_LINE_BYTES || !line.starts_with(OPEN_BRACE) {
        return false;
    }
    if line[1..].windows(1).any(|w| w == OPEN_BRACE) {
        return false;
    }
    const SUFFIXES: [&[u8]; 7] = [
        br#","kind":"rewrite"}"#,
        br#","kind":"outcome"}"#,
        br#","kind":"slowed"}"#,
        br#","kind":"declared-unfit"}"#,
        br#","kind":"break"}"#,
        br#","kind":"notice"}"#,
        br#","kind":"fix"}"#,
    ];
    SUFFIXES.iter().any(|suf| line.ends_with(suf))
}

fn push_proof_bytes(proof: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.len() >= FRICTION_PROOF_BYTES {
        proof.clear();
        proof.extend_from_slice(&chunk[chunk.len() - FRICTION_PROOF_BYTES..]);
        return;
    }
    let total = proof.len() + chunk.len();
    if total > FRICTION_PROOF_BYTES {
        let drop = total - FRICTION_PROOF_BYTES;
        proof.drain(..drop);
    }
    proof.extend_from_slice(chunk);
}

fn index_friction_line(
    raw: &[u8],
    bypass_prefix: &str,
    excluded: &[String],
    out: &mut Vec<IndexedRefusal>,
) {
    use fleetd_infra::friction as ledger;
    if is_obvious_non_refusal_line(raw) {
        return;
    }
    let Ok(row) = fleetd_infra::json::decode::<Value>(raw) else { return };
    if ledger::excluded(&row, excluded) {
        return;
    }
    let at = row.get("ts").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc);
    let guard = ledger::token_of(row.get("guard"));
    if row.get("kind").and_then(Value::as_str) != Some(ledger::DECLARED) && (guard.is_empty() || at.is_none()) {
        return;
    }
    let Some(atf) = at.map(UtcTimestamp::as_unix_f64) else { return };
    if ledger::category(&row, bypass_prefix) != Some("refusal") {
        return;
    }
    let seat_lower = ledger::label(&row).to_lowercase();
    let reason = row.get("reason").and_then(Value::as_str).unwrap_or("");
    let hay = format!("{guard} {reason}").to_lowercase();
    let helper = hay.contains("helper") || hay.contains("subagent") || hay.contains("spawn");
    out.push(IndexedRefusal {
        seat_lower,
        at: atf,
        guard,
        helper,
        last: last_text(&row),
    });
}

fn load_friction_generation(
    path: &Path,
    bypass_prefix: &str,
    excluded: &[String],
    cache: &Mutex<FrictionCache>,
) -> Option<Arc<Vec<IndexedRefusal>>> {
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
    let meta_res = std::fs::symlink_metadata(path);
    let before = match &meta_res {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            hold(cache).evict(path);
            return Some(Arc::new(Vec::new()));
        }
        Err(_) => {
            hold(cache).evict(path);
            return None;
        }
        Ok(m) if !m.is_file() => {
            hold(cache).evict(path);
            return None;
        }
        Ok(_) => fleetd_infra::filecache::settled_file(path),
    };
    let candidate = hold(cache).lookup(path, before, bypass_prefix, excluded);
    if let Some(FrictionLookup::Exact(rows)) = candidate {
        return Some(rows);
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            hold(cache).evict(path);
            return Some(Arc::new(Vec::new()));
        }
        Err(_) => {
            hold(cache).evict(path);
            return None;
        }
    };
    let Ok(fmeta) = file.metadata() else {
        hold(cache).evict(path);
        return None;
    };
    if !fmeta.is_file() {
        hold(cache).evict(path);
        return None;
    }
    let fstamp = FileStamp::from_meta(&fmeta);
    let flen = fmeta.len();

    let (start_off, mut proof, mut rows) = match candidate {
        Some(FrictionLookup::Append { dev, ino, cursor, proof: prev_proof, rows: prev_rows })
            if fstamp.dev == dev && fstamp.ino == ino && flen > cursor =>
        {
            let probe_len = prev_proof.len();
            let probe_ok = cursor.checked_sub(probe_len as u64).is_some_and(|off| {
                let mut buf = vec![0u8; probe_len];
                file.seek(SeekFrom::Start(off)).is_ok()
                    && file.read_exact(&mut buf).is_ok()
                    && buf == prev_proof
            });
            if probe_ok && file.seek(SeekFrom::Start(cursor)).is_ok() {
                (cursor, prev_proof, (*prev_rows).clone())
            } else {
                let _ = file.seek(SeekFrom::Start(0));
                (0u64, Vec::new(), Vec::new())
            }
        }
        _ => (0u64, Vec::new(), Vec::new()),
    };

    let mut pos = start_off;
    let mut last_complete_end = start_off;
    {
        let mut reader = BufReader::with_capacity(64 << 10, &mut file);
        let mut line = Vec::with_capacity(512);
        loop {
            line.clear();
            let Ok(n) = reader.read_until(b'\n', &mut line) else {
                hold(cache).evict(path);
                return None;
            };
            if n == 0 {
                break;
            }
            pos = pos.saturating_add(n as u64);
            if line.ends_with(b"\n") {
                last_complete_end = pos;
                push_proof_bytes(&mut proof, &line);
            }
            index_friction_line(&line, bypass_prefix, excluded, &mut rows);
        }
    }
    if flen >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    let arc = Arc::new(rows);
    let still_same = fleetd_infra::filecache::settled_file(path).is_some_and(|(after_stamp, _)| after_stamp == fstamp);
    if still_same {
        hold(cache).put(
            path.to_path_buf(),
            FrictionFileCache {
                stamp: fstamp,
                bypass_prefix: bypass_prefix.to_owned(),
                excluded: excluded.to_vec(),
                cursor: last_complete_end,
                proof,
                rows: Arc::clone(&arc),
                used: 0,
            },
        );
    } else {
        hold(cache).evict(path);
    }
    Some(arc)
}

fn friction_window(
    state: &Path,
    seat: &str,
    days: f64,
    since: f64,
    now: f64,
    setting: &Setting,
    cache: &Mutex<FrictionCache>,
) -> Option<FrictionFacts> {
    use fleetd_infra::friction as ledger;
    let base = state.join("friction.jsonl");
    let bypass_prefix = text(setting, "friction.bypass_prefix");
    let bypass_prefix = if bypass_prefix.is_empty() { "bypass:".to_owned() } else { bypass_prefix };
    let retain_days = num(setting, "friction.retain_days", 29.0).max(0.0) as i64;
    let excluded: Vec<String> = setting("telemetry.exclude_project_prefixes")
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    // The verb windows whole days; the row's `mood.ask_facts_days` may be fractional, so the file window
    // rounds UP (a superset — each row's own `ts` still decides the count, exactly as the census folds it).
    let files = ledger::read_generations(&base, days.ceil() as i64, now, retain_days);
    let seat_lower = seat.to_lowercase();
    let (mut n, mut helpers) = (0usize, 0usize);
    let mut guards: BTreeMap<String, usize> = BTreeMap::new();
    let mut newest: Option<(f64, String)> = None;
    for path in files {
        let rows = load_friction_generation(&path, &bypass_prefix, &excluded, cache)?;
        for row in rows.iter() {
            if !(since..=now).contains(&row.at) || row.seat_lower != seat_lower {
                continue;
            }
            n += 1;
            if row.helper {
                helpers += 1;
            }
            if !row.guard.is_empty() {
                *guards.entry(row.guard.clone()).or_default() += 1;
            }
            if newest.as_ref().is_none_or(|(t, _)| row.at >= *t) {
                if let Some(words) = &row.last {
                    newest = Some((row.at, words.clone()));
                }
            }
        }
    }
    let mut top: Vec<(String, usize)> = guards.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Some(FrictionFacts { count: n, helpers, top, last: newest.map(|(_, w)| w) })
}

/// When `seat` last brought a change to main, by the landing's logs; None when they do not say.
fn last_land(shared: &Shared, seat: &str) -> Option<f64> {
    let (landed, _) = shared.seams.lands.as_ref()?();
    let at = landed.iter().filter(|l| l.seat.eq_ignore_ascii_case(seat)).map(|l| l.at_ms).max()?;
    Some(at as f64 / 1000.0)
}

#[cfg(test)]
mod sub_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_row(state: &str, title: &str, owner: Option<&str>, closed_at: Option<f64>) -> Arc<Map<String, Value>> {
        let mut m = Map::new();
        m.insert("state".into(), json!(state));
        m.insert("title".into(), json!(title));
        if let Some(o) = owner {
            m.insert("owner".into(), json!(o));
        }
        if let Some(at) = closed_at {
            m.insert("closed".into(), json!({"at": at, "why": "done", "by": "lead-1"}));
        }
        Arc::new(m)
    }

    /// A scratch `<tmp>/moodsub-<tag>-<pid>` holding `global/.state/`; returns (root to remove, global).
    fn workdir(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("moodsub-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        std::fs::create_dir_all(global.join(".state")).expect("mkdir");
        (root, global)
    }

    /// The `Shared` the sub tests fire over: the scratch `global` as state root, no chat dir, the given seams.
    fn test_shared(global: &Path, setting: Setting, tell: fleetd_bones::bnw::Tell, rows: Option<fleetd_bones::bnw::Rows>) -> Arc<Shared> {
        Arc::new(Shared::new(global, global, None, Seams { setting, relaunch: None, tell: Some(tell), rows, lands: None }))
    }

    /// A tell that records every (to, body, key) it is asked to say.
    #[allow(clippy::type_complexity)]
    fn recorder() -> (Arc<Mutex<Vec<(String, String, String)>>>, fleetd_bones::bnw::Tell) {
        let told = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let t_ref = Arc::clone(&told);
        let tell: fleetd_bones::bnw::Tell = Arc::new(move |to: &str, body: &str, key: &str| {
            t_ref.lock().unwrap().push((to.to_owned(), body.to_owned(), key.to_owned()));
            Ok(())
        });
        (told, tell)
    }

    #[test]
    fn sub_key_and_fire_cache_cured_and_owned_scans_and_invalidate_on_union_or_release_change() {
        let (root, global) = workdir("cache");
        let estate = root.join("estate");
        let sha1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sha2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        std::fs::create_dir_all(global.join(".state/seat-mood")).unwrap();
        std::fs::create_dir_all(estate.join("releases").join(sha1)).unwrap();
        std::fs::create_dir_all(estate.join("releases").join(sha2)).unwrap();
        let live_link = estate.join("live");
        std::os::unix::fs::symlink(estate.join("releases").join(sha1), &live_link).unwrap();

        let rel_at = std::fs::symlink_metadata(&live_link)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();

        // Include non-ASCII titles (em-dash) to verify exact non-ASCII title matching parity.
        let mut map = BTreeMap::new();
        map.insert(
            "task/1".to_owned(),
            make_row("done", "Fix — PAIN:Slow-Land regression", Some("lead-1"), Some(rel_at - 60.0)),
        );
        map.insert(
            "task/2".to_owned(),
            make_row("open", "Investigate — slow-land latency", Some("lead-1"), None),
        );
        map.insert(
            "task/3".to_owned(),
            make_row("open", "Unblock — seat-alpha checks", Some("lead-1"), None),
        );
        let union1: Union = Arc::new(map.clone());
        let current_union = Arc::new(Mutex::new(Arc::clone(&union1)));
        let rows_calls = Arc::new(AtomicUsize::new(0));
        let u_ref = Arc::clone(&current_union);
        let rc_ref = Arc::clone(&rows_calls);
        let rows_seam: crate::bodies::Rows = Arc::new(move || {
            rc_ref.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::clone(&u_ref.lock().unwrap()))
        });

        let estate_str = estate.to_string_lossy().into_owned();
        let setting: Setting = Arc::new(move |k: &str| match k {
            "alive.mood" => json!(true),
            "mood.lead_seat" => json!("lead-1"),
            "mood.obligation_seats" => json!(1),
            "mood.obligation_low_rating" => json!(2),
            k if k == crate::seathooks::ESTATE_ROOT_KEY => json!(estate_str),
            _ => Value::Null,
        });

        let (told, tell) = recorder();

        let bones = Bones::start(&global).expect("start bones");
        let shared = test_shared(&global, setting, tell, Some(rows_seam));
        let sub = Sub { shared: Arc::clone(&shared), opener: bones.opener(), last_key: None };

        let mut st = MoodState::default();
        st.pain_seats.insert("slow-land".to_owned(), vec!["seat-alpha".to_owned()]);
        st.low_ratings.push(Low {
            seat: "seat-alpha".to_owned(),
            at: rel_at,
            rating: 1,
            why: Some("slow".into()),
            blocker: None,
            pains: Vec::new(),
        });

        CURED_SCAN_CALLS.with(|c| c.set(0));
        OWNED_PAIN_SCAN_CALLS.with(|c| c.set(0));
        OWNED_SEAT_SCAN_CALLS.with(|c| c.set(0));

        // 1. Run Sub::run-equivalent sequence: key() then fire() on the same Arc<Union> + live release.
        let mut sub_runner = sub;
        *hold(&shared.state) = st.clone();
        let out = sub_runner.run_at(rel_at + 10.0, instant(rel_at + 10.0));
        assert!(matches!(out, Outcome::Changed), "first run fires: {out:?}");
        assert_eq!(
            CURED_SCAN_CALLS.with(std::cell::Cell::get),
            1,
            "key() + fire() on the same Arc<Union> and release must scan cured_in_live_release once, not twice"
        );
        assert_eq!(OWNED_PAIN_SCAN_CALLS.with(std::cell::Cell::get), 1, "owned_for_pain scanned once");
        assert_eq!(OWNED_SEAT_SCAN_CALLS.with(std::cell::Cell::get), 1, "owned_for_seat scanned once");
        assert_eq!(rows_calls.load(Ordering::SeqCst), 1, "run_at() must load shared.rows() once across key + fire");
        assert!(
            told.lock().unwrap().iter().any(|(_, _, k)| k == &format!("mood-cure/slow-land/seat-alpha/{}", &sha1[..10])),
            "non-ASCII title closed cure must trigger cure recheck tell: {:?}",
            told.lock().unwrap()
        );

        // 2. Repeated key() + fire() on the same Arc<Union> and release must hit OwnedCache with 0 extra scans.
        let _k2 = sub_runner.key(&st);
        let _f2 = sub_runner.fire(&st, rel_at + 20.0, instant(rel_at + 20.0));
        assert_eq!(
            CURED_SCAN_CALLS.with(std::cell::Cell::get),
            1,
            "repeated key() + fire() with same Union and release must hit cured cache"
        );
        assert_eq!(
            OWNED_PAIN_SCAN_CALLS.with(std::cell::Cell::get),
            1,
            "repeated fire() with same Union must hit OwnedCache for owned_pain_for"
        );
        assert_eq!(
            OWNED_SEAT_SCAN_CALLS.with(std::cell::Cell::get),
            1,
            "repeated fire() with same Union must hit OwnedCache for owned_seat"
        );

        // 3. Swapping to a new Arc<Union> invalidates cured + owned caches immediately.
        let mut map2 = map;
        map2.remove("task/1");
        *current_union.lock().unwrap() = Arc::new(map2);
        let k_new_union = sub_runner.key(&st);
        assert_eq!(
            CURED_SCAN_CALLS.with(std::cell::Cell::get),
            2,
            "new Arc<Union> must invalidate cured cache"
        );
        assert!(!k_new_union.contains(sha1), "removed cure row must no longer appear in key: {k_new_union}");

        // 4. Restoring union1 and pointing live release to sha2 invalidates cured cache immediately.
        *current_union.lock().unwrap() = Arc::clone(&union1);
        let _ = sub_runner.key(&st); // scan #3 on union1 + sha1
        assert_eq!(CURED_SCAN_CALLS.with(std::cell::Cell::get), 3);
        std::fs::remove_file(&live_link).unwrap();
        std::os::unix::fs::symlink(estate.join("releases").join(sha2), &live_link).unwrap();
        let k_new_rel = sub_runner.key(&st);
        assert_eq!(
            CURED_SCAN_CALLS.with(std::cell::Cell::get),
            4,
            "new live release commit must invalidate cured cache even on the same Arc<Union>"
        );
        assert!(k_new_rel.contains(sha2), "key must reflect new live release commit {sha2}: {k_new_rel}");

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_live_count_holds_only_names_a_seat_record_names() {
        let (root, global) = workdir("live-agents");
        let mdir = global.join(".state/seat-mood");
        let seats = global.join("fleetd-front").join("seats");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::create_dir_all(&seats).unwrap();
        let now = 1_800_000_000.0_f64;
        for probe in ["hook-decision-probe", "seat-a", "seat-b"] {
            std::fs::write(mdir.join(format!("{probe}{MEASURED}")),
                json!({"state": "flowing", "score": 6, "cause": "refusals", "seat": probe, "at": now - 60.0}).to_string()).unwrap();
        }
        std::fs::write(seats.join("test-stand-in.json"), json!({"name": "test-stand-in", "test": true, "end_date": now + 600.0}).to_string()).unwrap();
        std::fs::write(mdir.join(format!("test-stand-in{MEASURED}")),
            json!({"state": "flowing", "at": now - 60.0}).to_string()).unwrap();
        // The control: a real agent, its record and its reading.
        std::fs::write(seats.join("real-agent.json"), json!({"name": "real-agent"}).to_string()).unwrap();
        std::fs::write(mdir.join(format!("real-agent{MEASURED}")),
            json!({"state": "flowing", "at": now - 60.0}).to_string()).unwrap();

        let setting: Setting = Arc::new(|k: &str| match k {
            "mood.measured_levels" => json!(["flowing=4"]),
            _ => Value::Null,
        });
        let st = refresh(&global, &setting, now);
        let live: Vec<&str> = st.live.iter().map(|r| r.seat.as_str()).collect();
        assert_eq!(live, ["real-agent"], "a name with no seat record is no agent, and a TEST seat is none: {live:?}");
        let said = lines(&st, now).join("\n");
        for ghost in ["hook-decision-probe", "seat-a", "seat-b", "test-stand-in"] {
            assert!(!said.contains(ghost), "`fleet q mood` names {ghost}, which no seat record names:\n{said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_unanswered_ask_spell_is_a_new_occasion_and_is_told() {
        let (root, global) = workdir("occasion");

        let setting: Setting = Arc::new(|k: &str| match k {
            "alive.mood" => json!(true),
            "mood.lead_seat" => json!("lead-1"),
            "mood.obligation_unanswered_asks" => json!(2),
            _ => Value::Null,
        });
        let (told, tell) = recorder();
        let bones = Bones::start(&global).expect("start bones");
        let shared = test_shared(&global, setting, tell, None);
        let sub = Sub { shared, opener: bones.opener(), last_key: None };

        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        // Spell one: the seat's check-in at c1 went unanswered. Spell two: it answered at c2 and went stale again —
        // a new occasion even though the seat and the day are the same.
        let (c1, c2) = (now - 300_000.0, now - 200_000.0);
        let spell = |occasion: f64, unanswered: usize| {
            let mut st = MoodState::default();
            st.ask_stale.push(AskStale { seat: "a1".into(), unanswered, occasion });
            st
        };
        assert!(sub.fire(&spell(c1, 3), now, instant(now)).is_empty(), "spell one fires clean");
        assert!(sub.fire(&spell(c2, 2), now, instant(now)).is_empty(), "spell two fires clean");

        let keys: Vec<String> = told.lock().unwrap().iter().map(|t| t.2.clone()).collect();
        let (k1, k2) = (format!("mood/ask/a1/{}", occasion_ms(c1)), format!("mood/ask/a1/{}", occasion_ms(c2)));
        assert!(keys.contains(&k1) && keys.contains(&k2), "each spell's tell names its occasion: {keys:?}");
        assert!(bones.held(&format!("mood-ask/a1/{}", occasion_ms(c1))).is_some(), "spell one's obligation stands");
        assert!(bones.held(&format!("mood-ask/a1/{}", occasion_ms(c2))).is_some(), "spell two's obligation stands");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: stuck: `moodsub::Shared::said_itself` previously called uncached `read_no_follow(..., 1 MiB, true)`
    /// on every chat room modified in the last 2h every 60s (~11+ MiB/pass on `bones-clock`); settled unchanged
    /// rooms must read 0 B and appended rooms must read O(delta) bytes while failing closed on symlinks.
    #[cfg(target_os = "linux")]
    #[test]
    fn said_itself_caches_settled_rooms_and_tails_appends_incrementally() {
        use std::io::Write as _;
        let (root, global) = workdir("said-itself-rchar");
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let now = fleetd_bones::clock::now_utc().as_unix_f64();
        let ts_old = fleetd_infra::time::epoch_ts_f64(now - 300.0);
        let pad = "p".repeat(1000);
        // 12 active rooms x ~500 KiB (~6 MiB total) so an uncached re-read fails loudly.
        for i in 0..12usize {
            let mut buf = String::with_capacity(520_000);
            for j in 0..460usize {
                buf.push_str(
                    &json!({"id": format!("r-{i}-{j}"), "from": "peer", "ts": ts_old, "text": format!("chat {j} {pad}")}).to_string(),
                );
                buf.push('\n');
            }
            std::fs::write(chat_dir.join(format!("room-{i:02}.jsonl")), buf).unwrap();
        }

        let setting: Setting = Arc::new(|k: &str| match k {
            "mood.selfcheck_answers_s" => json!(7200.0),
            _ => Value::Null,
        });
        let shared = Shared::new(
            &global,
            &global,
            Some(&chat_dir),
            Seams { setting, relaunch: None, tell: None, rows: None, lands: None },
        );
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        // Cold pass populates per-room self-check state.
        assert!(!shared.said_itself("seat-a", now));

        // Second pass > 60s later over unchanged settled rooms must read < 16 KiB (not ~6 MiB).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(!shared.said_itself("seat-a", now + 65.0));
        let warm_unchanged = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);

        // Appending 1 self-check row to room-00 must read only O(delta) (< 16 KiB) and detect seat-a.
        let ts_new = fleetd_infra::time::epoch_ts_f64(now + 125.0);
        let mut f = std::fs::OpenOptions::new().append(true).open(chat_dir.join("room-00.jsonl")).unwrap();
        writeln!(f, "{}", json!({"id": "sc-1", "from": "seat-a", "ts": ts_new, "text": "[self-check] flowing"})).unwrap();
        drop(f);
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let found = shared.said_itself("seat-a", now + 130.0);
        let append_delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        eprintln!("[METRIC moodsub_said_itself] warm_unchanged={warm_unchanged} append_delta={append_delta}");
        assert!(found, "appended self-check must be detected");
        assert!(warm_unchanged < 16 * 1024, "unchanged rooms must not be re-read (< 16 KiB), read {warm_unchanged} B");
        assert!(append_delta < 16 * 1024, "1-line append must read O(delta) (< 16 KiB), read {append_delta} B");

        // Fail-closed: replacing room-00 with a symlink drops its cached self-check.
        let decoy = root.join("decoy.jsonl");
        std::fs::write(&decoy, format!("{}\n", json!({"id": "sc-2", "from": "seat-a", "ts": ts_new, "text": "[self-check] decoy"}))).unwrap();
        std::fs::remove_file(chat_dir.join("room-00.jsonl")).unwrap();
        std::os::unix::fs::symlink(&decoy, chat_dir.join("room-00.jsonl")).unwrap();
        assert!(!shared.said_itself("seat-a", now + 200.0), "symlinked room must fail closed");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fifth_case_test_seat_gets_no_mood_obligation() {
        let now = 1_798_184_900.0;
        let root = std::env::temp_dir().join(format!("moodsub-test-seat-14838-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mdir = root.join(".state/seat-mood");
        let sdir = root.join("seats");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::create_dir_all(&sdir).unwrap();
        for (seat, rec) in [
            ("standin-a", json!({"seat": "standin-a", "title": "standin (TEST seat)", "test": {"for": "live verify", "until": now + 3600.0}})),
            ("standin-b", json!({"seat": "standin-b", "title": "standin (TEST seat)"})),
            ("real-seat", json!({"seat": "real-seat", "title": "worker"})),
        ] {
            std::fs::write(sdir.join(format!("{seat}.json")), rec.to_string()).unwrap();
            std::fs::write(mdir.join(format!("{seat}.measured")), json!({"state": "quiet", "at": now - 60.0}).to_string()).unwrap();
            std::fs::write(mdir.join(format!("{seat}.asked")), json!({"at": now - 10.0, "asks": [now - 100.0, now - 10.0]}).to_string()).unwrap();
        }
        let setting: Setting = Arc::new(|k: &str| match k {
            "mood.measured_levels" => json!(["quiet=3"]),
            _ => Value::Null,
        });
        let shared = Shared::new(&root, &root, None, Seams { setting, relaunch: None, tell: None, rows: None, lands: None });
        assert!(shared.cannot_answer("standin-a", now), "test-marked seat must not be asked for mood");
        assert!(shared.cannot_answer("standin-b", now), "TEST-titled seat must not be asked for mood");
        assert!(!shared.cannot_answer("real-seat", now), "control: live real seat is still checked");
        let st = shared.refresh(now);
        let asked: Vec<&str> = st.ask_stale.iter().map(|a| a.seat.as_str()).collect();
        assert_eq!(asked, ["real-seat"], "TEST stand-ins must be excluded from stale mood asks: {asked:?}");
        assert_eq!(st.asked.keys().map(String::as_str).collect::<Vec<_>>(), ["real-seat"],
                   "TEST stand-ins leave number()'s asks too: {:?}", st.asked.keys().collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&root);
    }
}
