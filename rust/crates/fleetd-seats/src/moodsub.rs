//!   (2a) when `mood.obligation_seats` seats name the same pain inside 24 h (`mood::FRESH_S`), one obligation `mood-pain/<slug>`
//!   lands on the lead naming the pain, the seats, and whether an owned row already exists; it clears when one does
//!   or fewer seats name it;
//!   (2b) when any seat rates `mood.obligation_low_rating` (3) or under, or says an unhappy word, `mood-low/<seat>`,
//!   owned by the keeper of the trouble's area in the seat's project, else the keeper of agents
//!   (`fleet expert who agents`), else its lead; only the seat's own better rating
//!   ends it, and after 30 minutes with no row answering it the lead is told;
//!   (3)  when the cure for a named pain is in the live release, the seats that named it are asked once to check in again.

use fleetd_infra::filecache::FileStamp;
use fleetd_infra::keeperasks::push_ask;
use crate::bodies::{num, on, text, words, Seams, Setting};
use fleetd_bones::clock::{hold, Body, Ctx, Input, JsonlCursor, Mount, Outcome};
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

pub type CommentRow = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

pub type CloseMoodAsk = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Optional write/close doors for `moodsub` bound by `fleetd-front` (`landtasks::comment_row`,
/// `landtell::mood_ask_close`).
#[derive(Clone, Default)]
pub struct MoodDoors {
    pub comment_row: Option<CommentRow>,
    pub close_mood_ask: Option<CloseMoodAsk>,
    pub rows_watch: Option<Vec<PathBuf>>,
}
const HELPER_WAIT_S: u64 = 1800;
/// Known pain slugs extracted from check-in blocker text when no explicit `pain:<slug>` is given.
const KNOWN_PAINS_DEFAULT: &[&str] = &["replay", "release-moves", "compaction", "gate-timeout"];
pub const NO_CAUSE_PAINS: &[&str] = &["slug", "other", "misc", "none"];
/// A rating at or under this is unhappy when `mood.obligation_low_rating` is not set.
const LOW_RATING: f64 = 3.0;
/// Measured mood state-to-level mapping (1 very unhappy to 5 happy).
pub const MEASURED_LEVELS_DEFAULT: &[&str] = &["flowing=4", "grinding=2", "stuck=1", "idle=4", "walled=3", "blocked-on-owner=3"];
const DEFAULT_RECHECK_MESSAGE: &str = "The cure for pain:%(slug)s is in live release %(release)s. Rate it: `fleet seat mood set <word> --rating 1-5`: does it still pain you?";
const MEASURED: &str = ".measured";
/// How long a seat's last `.measured` reading keeps the seat live (12h).
const LIVE_MEASURED_S: f64 = 43_200.0;
const ASK_WINDOW_S: f64 = 86_400.0;
/// How many agents' asks `fleet q mood` names by name: the most ignored, then the most owed.
const TOLD_SHOWN: usize = 5;
const ASKS_SHOWN: usize = 8;

/// Check-in staleness window: `mood.ask_every_s` + 1h grace (4h under the 3h default), falling back to
/// `LIVE_MEASURED_S` when asks are off (`mood.ask_every_s <= 0`).
fn checkin_stale_s(s: &Setting) -> f64 {
    let every = num(s, "mood.ask_every_s", 10_800.0);
    if every > 0.0 { every + 3_600.0 } else { LIVE_MEASURED_S }
}
/// The span a measured reading is scored over, and how new it may be to read as the seat plainly working
/// ([`measured_working`]). Read by both generations' sides of the ask (this module and `fleetd-hooks`' mood-ask door).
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

pub const LEVELS: [(i64, &str); 5] = crate::mood::LEVEL_PAIRS;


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

fn level(report: Option<&Report>, happy: &BTreeSet<String>, unhappy: &BTreeSet<String>) -> Option<i64> {
    let r = report?;
    Some(r.rating.unwrap_or(if happy.contains(&r.word) { 4 } else if unhappy.contains(&r.word) { 2 } else { 3 }))
}

/// {state: level} from `state=1..5` words.
pub fn measured_levels(words: &[String]) -> BTreeMap<String, i64> {
    words.iter().filter_map(|w| {
        let (state, value) = w.split_once('=')?;
        let lvl: i64 = value.trim().parse().ok().filter(|l| (1..=5).contains(l) && value.trim().bytes().all(|b| b.is_ascii_digit()))?;
        Some((state.trim().to_owned(), lvl))
    }).collect()
}

/// Default {state: level} map from [`MEASURED_LEVELS_DEFAULT`].
pub fn default_measured_levels() -> BTreeMap<String, i64> {
    let words: Vec<String> = MEASURED_LEVELS_DEFAULT.iter().map(|s| (*s).to_owned()).collect();
    measured_levels(&words)
}

pub fn measured_working(cause: Option<&str>, at: f64, now: f64, window_s: f64) -> bool {
    cause == Some("none") && (now - at).max(0.0) <= window_s
}

/// [`measured_working`] over one reading: the window is [`MEASURED_WINDOW_DEFAULT`], read
/// the same way on both sides of the ask.
pub fn measured_working_reading(_s: &Setting, cause: Option<&str>, at: f64, now: f64) -> bool {
    measured_working(cause, at, now, MEASURED_WINDOW_DEFAULT)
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
    for word in NO_CAUSE_PAINS {
        out.remove(*word);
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

fn trouble_asks(blocker: Option<&str>, why: Option<&str>, pains: &[String]) -> Vec<String> {
    let text = [blocker, why].into_iter().flatten().collect::<Vec<_>>().join(" ");
    let mut asks = Vec::new();
    for pain in pains {
        push_ask(&mut asks, pain);
    }
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')));
        if token.contains('/') {
            push_ask(&mut asks, token);
        }
    }
    for word in crate::realms::words(&text) {
        push_ask(&mut asks, &word);
    }
    asks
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
    /// `None`: no current measured reading, and `state` is the words saying so.
    pub measured_at: Option<f64>,
    pub state: String,
    pub working: bool,
    pub stale: bool,
    /// The instant this row's seat last woke (`started_at`): when the seat was launched, which is also when it woke from a sleep.
    pub started_at: Option<f64>,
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

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AskFate {
    /// Every ask the mark holds, however old.
    pub asked: usize,
    /// An ask with a check-in of the seat's own after it and before the next one.
    pub answered: usize,
    /// An unanswered ask under [`ASK_WINDOW_S`] old: the seat has had its day and no more, so it is still owed.
    pub open: usize,
    /// An unanswered ask of a day old or more, with no rest or sleep at the ask: the seat had its day and did not
    /// answer. An ask under [`ASK_WINDOW_S`] old is open, however many turns its seat has taken since.
    pub ignored: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AskRow {
    pub fate: AskFate,
    pub told: Vec<serde_json::Value>,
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
    pub fates: BTreeMap<String, AskRow>,
    pub counts: BTreeMap<i64, i64>,
    pub pain_seats: BTreeMap<String, Vec<String>>,
    /// When each `(slug, seat)` of `pain_seats` last named its pain: the check-in that carries the word.
    pub pain_named: BTreeMap<(String, String), f64>,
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

fn rest_at(global: &Path, seat: &str) -> Option<f64> {
    use crate::wake::{read::rest_record, Reader};
    match rest_record(global, seat) {
        Reader::Read(r) => Some(r.at),
        _ => None,
    }
}

fn owes_nobody(rating: Option<i64>, pains: &[String]) -> bool {
    pains.is_empty() && rating.is_some_and(|r| r >= 4)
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

fn first_low_at(history: &HistoryMap, seat: &str, latest: &Verdict, low_bar: i64, unhappy: &BTreeSet<String>) -> f64 {
    let from = format!("{RATED}{}{RATED}", seat.to_lowercase());
    let mut entries: Vec<(&Value, f64)> = history.range(from.clone()..)
        .take_while(|(k, _)| k.starts_with(&from))
        .map(|(_, (row, at))| (row, *at))
        .collect();
    let mut first = latest.at;
    for (row, at) in entries.drain(..).rev() {
        if at > latest.at + 2.0 {
            continue;
        }
        let rating = row.get("rating").and_then(Value::as_i64);
        let word = row.get("word").and_then(Value::as_str).unwrap_or("");
        if rating.is_none() && !unhappy.contains(word) {
            continue;
        }
        let is_low = rating.map_or_else(|| unhappy.contains(word), |r| r <= low_bar);
        if is_low {
            first = first.min(at);
        } else {
            break;
        }
    }
    first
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
fn blocker_current(global: &Path, _s: &Setting, seat: &str, at: f64, now: f64, fresh_s: f64) -> bool {
    let age = (now - at).max(0.0);
    age <= fresh_s || (age <= 259_200.0 && !held_aside(global, seat, now))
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
    let fresh_s = crate::mood::FRESH_S;
    let low_bar = num(s, "mood.obligation_low_rating", LOW_RATING) as i64;
    let known: Vec<String> = KNOWN_PAINS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
    let happy: BTreeSet<String> = crate::mood::HAPPY_WORDS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
    let unhappy: BTreeSet<String> = crate::mood::UNHAPPY_WORDS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
    let levels = default_measured_levels();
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
        let blocked_now = blocked && blocker_current(global, s, seat, r.at, now, fresh_s);
        let low = verdict_of(&r, &unhappy)
            .or_else(|| last_rated(&history, seat))
            .filter(|v| v.low(low_bar, &unhappy) && !held_aside(global, seat, now));
        if stale && !blocked_now && low.is_none() {
            continue;
        }
        if !stale {
            for slug in &pains {
                st.pain_seats.entry(slug.clone()).or_default().push(seat.clone());
                st.pain_named.insert((slug.clone(), seat.clone()), r.at);
            }
        }
        if let Some(v) = low {
            let pains = extract_pains(&v.report(), &known);
            let since = first_low_at(&history, seat, &v, low_bar, &unhappy);
            st.low_ratings.push(Low { seat: seat.clone(), at: since, rating: v.rating.unwrap_or(2), blocker: v.blocker, why: v.why, pains });
        }
        if blocked_now {
            st.flagged.push(Flagged { seat: seat.clone(), at: r.at, rating: r.rating, blocker: r.blocker.clone(),
                                      why: r.why.clone(), pains });
        }
    }
    let mut ranked: Vec<(&String, usize)> = st.pain_seats.iter().map(|(k, v)| (k, v.len())).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    st.top_pain = ranked.first().map(|(k, n)| ((*k).clone(), *n));
    st.stale_s = checkin_stale_s(s);
    let measured_names = listed.iter().filter_map(|n| n.strip_suffix(MEASURED));
    let names: BTreeSet<String> = measured_names.chain(seats.iter().map(String::as_str)).map(str::to_owned).collect();
    let rests = crate::lifecycle::rest_dir(global);
    let guest_words = s(crate::duty::GUEST_SESSIONS_KEY);
    for seat in names {
        if !crate::record::record_exists(seats_root, &seat) {
            continue;
        }
        let meas = cache.raw_measured(&mdir, &listed_set, &seat, &mut pass_measured)
            .filter(|m| levels.contains_key(&m.state) && now - m.at <= LIVE_MEASURED_S);
        let own_report = cache.own_report(&mdir, &listed_set, &seat, &mut pass_json);
        let entry = combine_latest(own_report, &seat, &history);
        let checkin_at = real_checkin_at(entry.as_ref(), &seat, &history);
        let stale = checkin_at.is_none_or(|c| now - c > st.stale_s);
        if meas.is_none() && stale {
            continue;
        }
        let record = crate::record::record_read(seats_root, &seat).ok().flatten().unwrap_or_default();
        let archived = matches!(crate::record::archive_live(global, &seat), Ok((Some(_), None)));
        let state = if archived { crate::state::ARCHIVED } else { "" };
        if crate::record::is_test_seat(&record)
            || crate::home::left(&rests, &seat, &record, state, now)
            || held_aside(global, &seat, now)
        {
            continue;
        }
        let working = meas.as_ref().is_some_and(|m| measured_working_reading(s, m.cause.as_deref(), m.at, now));
        let (state, measured_at) = match meas {
            Some(m) => (m.state, Some(m.at)),
            None if crate::duty::guest_of(Some(&guest_words), global, &seat).is_some() => ("not measured (another computer)".into(), None),
            None => ("not measured".into(), None),
        };
        let started_at = record.get("started_at").and_then(Value::as_f64).filter(|t| *t > 0.0);
        st.live.push(LiveRow { seat, word: entry.map(|(r, _)| r.word), measured_at, state, working, stale, checkin_at, started_at });
    }
    st.live.sort_by(|a, b| (a.checkin_at.is_some(), a.checkin_at.unwrap_or(0.0)).partial_cmp(&(b.checkin_at.is_some(), b.checkin_at.unwrap_or(0.0)))
        .unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.seat.cmp(&b.seat)));
    for seat in listed.iter().filter_map(|n| n.strip_suffix(".asked"))
        .filter(|seat| !held_aside(global, seat, now) && !is_test(seat) && crate::record::record_exists(seats_root, seat)) {
        let mut all = cache.asked_times(&mdir, Some(&listed_set), seat);
        if all.is_empty() {
            continue;
        }
        all.sort_by(f64::total_cmp);
        let mut fate = AskFate::default();
        let mut asked_in_day = Vec::new();
        for (i, ask) in all.iter().enumerate() {
            let next = all.get(i + 1).copied().unwrap_or(f64::INFINITY);
            // Answered: a check-in of the seat's own after the ask and before the next one, as the ledger spells it
            // (a seat's own `.json` is its last check-in, and its own history row is the one that follows it).
            let answered = history.iter()
                .any(|(_, (row, at))| row.get("seat").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(seat))
                                      && *at >= *ask && *at < next)
                || cache.own_report_direct(&mdir, seat).is_some_and(|(report, is_system)| {
                    !is_system && report.at >= *ask && report.at < next
                });
            let fate_row = if answered {
                fate.answered += 1;
                "answered"
            } else if now - *ask < ASK_WINDOW_S {
                // Younger than a day it is still owed: the brief's own reading (an ask under 24 h with no answer is
                // open), and a seat that has finished its turn is not thereby called ignoring.
                fate.open += 1;
                "open"
            } else if held_aside(global, seat, now)
                || rest_at(global, seat).is_some_and(|rest| *ask <= rest) {
                fate.open += 1;
                "owed: at rest"
            } else {
                fate.ignored += 1;
                "ignored"
            };
            asked_in_day.push((ask, fate_row));
        }
        fate.asked = all.len();
        asked_in_day.sort_by(|a, b| (b.1 == "ignored").cmp(&(a.1 == "ignored")).then_with(|| b.0.total_cmp(a.0)));
        let told: Vec<_> = asked_in_day.iter().take(ASKS_SHOWN)
            .map(|(at, why)| json!({"at": (*at).round(), "why": why})).collect();
        st.fates.insert(seat.to_owned(), AskRow { fate, told });
        let asks = all.iter().copied().filter(|a| now - a <= ASK_WINDOW_S).collect::<Vec<_>>();
        if !asks.is_empty() {
            st.asked.insert(seat.to_owned(), asks);
        }
    }
    const UNANSWERED_ASKS_BAR: usize = 2;
    let ask_bar = UNANSWERED_ASKS_BAR;
    // The working seat's second bar never sits under the ordinary one: a working agent is let out MORE rope, never less.
    let work_bar = 3_usize.max(ask_bar);
    let seat_words = words(s, fleetd_infra::seatkeeps::KEY);
    let asked_for_mood = |seat: &str| !fleetd_infra::seatkeeps::drops(seat_words.iter().map(String::as_str), seat, "mood");
    for row in st.live.iter().filter(|r| r.stale && asked_for_mood(&r.seat) && !held_aside(global, &r.seat, now)) {
        let asks = cache.asked_times(&mdir, Some(&listed_set), &row.seat);
        let bound = rest_at(global, &row.seat).into_iter().chain(row.started_at).max_by(f64::total_cmp);
        let unanswered = asks.iter()
            .filter(|a| row.checkin_at.is_none_or(|c| **a > c) && bound.is_none_or(|r| **a > r))
            .count();
        let bar = if row.working { work_bar } else { ask_bar };
        if unanswered >= bar {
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
    out.push(format!("  check-ins: {stale} of {} live seats stale (older than {})", st.live.len(), ago(st.stale_s)));
    let age = |at: Option<f64>| at.map_or_else(|| "never".into(), |a| format!("{} ago", ago(now - a)));
    for r in &st.live {
        let measured = match r.measured_at {
            Some(at) => format!("measured {} {}", r.state, age(Some(at))),
            None => r.state.clone(),
        };
        out.push(format!("    {:<36} check-in {:<8} {:<12} {measured}{}", r.seat, age(r.checkin_at), r.word.as_deref().unwrap_or("-"),
                         if r.stale { "  STALE" } else { "" }));
    }
    out
}

// -- the subscription ---------------------------------------------------------------------------------------------------------

const CLOSED: [&str; 5] = ["done", "closed", "abandoned", "archived", "cancelled"];

fn is_open_owned(r: &Map<String, Value>) -> bool {
    let state = r.get("state").or_else(|| r.get("status")).and_then(Value::as_str).unwrap_or("");
    !CLOSED.contains(&state) && r.get("owner").and_then(Value::as_str).is_some_and(|o| !o.is_empty())
}

fn open_owned<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>) -> impl Iterator<Item = (&String, &Map<String, Value>)> {
    rows.iter().map(|(id, r)| (id, r.borrow())).filter(|(_, r)| is_open_owned(r))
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

/// [`owned_for_pain`] over only one project's rows: a pain is a word, and a row of another project that holds it is no row of this agent's, so its owner hears nothing of it.
fn owned_for_pain_in(rows: &Union, slug: &str, project: Option<&str>) -> Option<(String, String)> {
    let Some(project) = project else { return owned_for_pain(rows, slug) };
    let ours: BTreeMap<String, &Map<String, Value>> = rows.iter()
        .filter(|(_, r)| r.get("project").and_then(Value::as_str) == Some(project))
        .map(|(id, r)| (id.clone(), std::borrow::Borrow::borrow(r))).collect();
    let class_ref = format!("friction-cause:pain|{slug}");
    owned_for_pain(&ours, slug).or_else(|| open_owned(rows).find(|(_, r)| has_ref(r, &class_ref))
        .map(|(id, r)| (id.clone(), r["owner"].as_str().unwrap_or("").to_owned())))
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

/// Whether `r` names `pain:<slug>`: a pain ref, or the slug as a word of its title (`hang` is not in `change`).
fn names_pain(r: &Map<String, Value>, slug: &str) -> bool {
    if has_ref(r, &format!("friction-cause:pain|{slug}")) || has_ref(r, &format!("mood:{slug}")) {
        return true;
    }
    let title = r.get("title").and_then(Value::as_str).unwrap_or("").to_lowercase();
    !slug.is_empty() && title.match_indices(slug).any(|(at, _)| {
        !title[..at].ends_with(|c: char| c.is_alphanumeric()) && !title[at + slug.len()..].starts_with(|c: char| c.is_alphanumeric())
    })
}

/// The commits `(checkout, sha)` that cure `pain:<slug>`: of each row naming it that a commit closed, newest close first.
/// A duplicate, fold, withdrawal or abandon is no cure. None at all while a row naming the pain, or the row a duplicate
/// of one was folded into, is still open.
fn pain_cures(rows: &Union, slug: &str) -> Vec<(String, String)> {
    #[cfg(test)]
    CURED_SCAN_CALLS.with(|c| c.set(c.get() + 1));
    let text = |v: Option<&Value>, k: &str| v.and_then(|v| v.get(k)).and_then(Value::as_str).unwrap_or("").to_owned();
    let state = |r: &Map<String, Value>| r.get("state").or_else(|| r.get("status")).and_then(Value::as_str).unwrap_or("").to_owned();
    let open = |r: &Map<String, Value>| !CLOSED.contains(&state(r).as_str());
    let mut cures: Vec<(f64, String, String)> = Vec::new();
    for r in rows.values().filter(|r| names_pain(r, slug)) {
        let why = text(r.get("closed"), "why");
        let folded_into = why.strip_prefix("duplicate-of ").and_then(|w| w.split_whitespace().next());
        if open(r) || folded_into.and_then(|id| rows.get(id)).is_some_and(|t| open(t)) {
            return Vec::new();
        }
        if !matches!(state(r).as_str(), "done" | "closed")
            || ["duplicate-of ", "folded", "owner-withdrawn "].iter().any(|p| why.starts_with(p))
        {
            continue;
        }
        let proof = r.get("closed_commit").or_else(|| r.get("observed").and_then(|o| o.get("commit")));
        let sha = text(proof, "sha");
        if crate::record::is_release_commit(&sha) {
            let at = r.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
            cures.push((at, text(proof, "repo"), sha));
        }
    }
    cures.sort_by(|a, b| b.0.total_cmp(&a.0));
    cures.into_iter().map(|(_, repo, sha)| (repo, sha)).collect()
}

/// Whether `release` holds `sha` in checkout `repo` (cached: git is asked once per commit and release).
fn release_holds(repo: &str, sha: &str, release: &str) -> Result<bool, String> {
    if sha == release {
        return Ok(true);
    }
    fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, release, || {
        let ran = crate::experts::git(repo, &["merge-base", "--is-ancestor", sha, release]);
        match ran.as_ref().and_then(|r| r.code()) {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(ran.map_or_else(|| "git did not answer".to_owned(), |r| r.err_text().trim().to_owned())),
        }
    })
}

/// The release that was live when an agent spoke at `at`: the newest other release laid down by then, else the oldest kept.
fn release_before<'a>(releases: &'a [(f64, String)], live: &str, at: f64) -> Option<&'a str> {
    let others = || releases.iter().filter(|(_, sha)| sha != live);
    others().filter(|(t, _)| *t <= at).max_by(|a, b| a.0.total_cmp(&b.0))
        .or_else(|| others().min_by(|a, b| a.0.total_cmp(&b.0)))
        .map(|(_, sha)| sha.as_str())
}

/// Whether a `release_holds` error means `repo` is an existing checkout that simply does not know the object
/// (another project's repo without fleet's release commit), not a missing dir, non-git dir, timeout, or spawn failure.
fn is_unknown_git_object(repo: &str, err: &str) -> bool {
    if !Path::new(repo).is_dir() {
        return false;
    }
    let lower = err.to_ascii_lowercase();
    lower.contains("not a valid object name")
        || lower.contains("not a valid commit")
        || lower.contains("bad object")
}

/// The estate's kept releases, each with the time its folder was laid down.
fn kept_releases(global: &Path, s: &Setting) -> Result<Vec<(f64, String)>, String> {
    let Some(root) = estate_root(global, s) else {
        return Ok(Vec::new());
    };
    let dir = root.join("releases");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut releases = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let Some(sha) = entry.file_name().into_string().ok().filter(|n| crate::record::is_release_commit(n)) else {
            continue;
        };
        let at = match entry.metadata().and_then(|m| m.modified()) {
            Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => d.as_secs_f64(),
                Err(_) => continue,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", entry.path().display())),
        };
        releases.push((at, sha));
    }
    Ok(releases)
}

fn phrase(shared: &Shared, seat: Option<&str>, now: f64) -> Option<String> {
    let s = &shared.seams.setting;
    if !on(s, "alive.mood") || !is_lead_seat(s, seat) {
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
    Named,
}

/// Bounded per-union lookup cache keyed on a `Weak` pointer to the current `Union` `Arc`: holds zero strong
/// references (never pins a superseded task union in RSS) and is ABA-proof because `upgrade()` succeeds only
/// while the exact original `Arc` allocation is still live.
#[derive(Default)]
struct OwnedCache {
    union: std::sync::Weak<BTreeMap<String, Arc<Map<String, Value>>>>,
    /// The union's open owned rows, the only ones that can own a seat or a pain.
    open: Option<Union>,
    entries: BTreeMap<(Owned, String), Option<(String, String)>>,
    cured_release: Option<(String, u64)>,
    cured_entries: BTreeMap<String, Vec<(String, String)>>,
}

impl OwnedCache {
    fn ensure_union(&mut self, rows: &Union) {
        if !self.union.upgrade().is_some_and(|prev| Arc::ptr_eq(&prev, rows)) {
            self.open = None;
            self.entries.clear();
            self.cured_entries.clear();
            self.cured_release = None;
            self.union = Arc::downgrade(rows);
        }
    }

    /// The open owned rows of `rows`, picked out once per union: every lookup of every obligation searches these, not
    /// every row ever filed.
    fn open(&mut self, rows: &Union) -> Union {
        self.ensure_union(rows);
        Arc::clone(self.open.get_or_insert_with(|| {
            Arc::new(rows.iter().filter(|(_, r)| is_open_owned(r)).map(|(id, r)| (id.clone(), Arc::clone(r))).collect())
        }))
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

    fn cures(&mut self, rows: &Union, slug: &str, release: (&str, f64)) -> Vec<(String, String)> {
        self.ensure_union(rows);
        let release = (release.0.to_owned(), release.1.to_bits());
        if self.cured_release.as_ref() != Some(&release) {
            self.cured_entries.clear();
            self.cured_release = Some(release);
        }
        if let Some(hit) = self.cured_entries.get(slug) {
            return hit.clone();
        }
        let res = pain_cures(rows, slug);
        if self.cured_entries.len() < OWNED_CACHE_CAP {
            self.cured_entries.insert(slug.to_owned(), res.clone());
        }
        res
    }
}

/// Which appended task rows can end one mood obligation, an agent's or a pain's. The union's ledgers take a line
/// every few seconds from everybody, and folding the rows for each cost 64 ms a wake with the answer "unchanged".
struct RowWake {
    seat_refs: [String; 2],
    pains: Vec<String>,
    cursors: BTreeMap<PathBuf, JsonlCursor>,
    /// Every row that named the seat or a pain at the last read, open or not: an append may carry only what changed. None
    /// until the rows read.
    named: Option<BTreeSet<String>>,
}

impl RowWake {
    fn new(shared: &Shared, seat: &str, pains: &[String]) -> Arc<Mutex<RowWake>> {
        let watched = shared.doors.rows_watch.iter().flatten().map(|path| (path.clone(), JsonlCursor::default()));
        Arc::new(Mutex::new(RowWake {
            seat_refs: [format!("seat:{seat}"), format!("mood:{seat}")],
            pains: pains.iter().map(|p| p.to_lowercase()).collect(),
            cursors: watched.collect(),
            named: None,
        }))
    }

    fn names(seat_refs: &[String], pains: &[String], row: &Map<String, Value>) -> bool {
        if seat_refs.iter().any(|r| has_ref(row, r)) {
            return true;
        }
        let refs = || row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        pains.iter().any(|p| refs().any(|r| r.to_lowercase().contains(p.as_str())) || title_contains_lower(row, p))
    }

    /// The task rows, marking where each ledger stood before them: what lands meanwhile is looked at on its own wake.
    fn rows(&mut self, shared: &Shared) -> Result<Union, String> {
        for (path, cursor) in &mut self.cursors {
            cursor.sync(path);
        }
        self.named = None;
        let rows = shared.rows()?;
        let named = rows.iter().filter(|(_, row)| Self::names(&self.seat_refs, &self.pains, row)).map(|(id, _)| id.clone());
        self.named = Some(named.collect());
        Ok(rows)
    }

    fn wants(&mut self, trigger: &str) -> bool {
        let Some((path, named)) = trigger.strip_prefix("file:").map(Path::new).zip(self.named.as_ref()) else { return true };
        let (seat_refs, pains) = (&self.seat_refs, &self.pains);
        self.cursors.get_mut(path).is_none_or(|cursor| cursor.any_relevant(path, |row| {
            row.contains_key("continued_as") || Self::names(seat_refs, pains, row)
                || row.get("id").and_then(Value::as_str).is_some_and(|id| named.contains(id))
        }))
    }
}

/// The kernel's wake filter over one [`RowWake`].
fn waking(wake: &Arc<Mutex<RowWake>>) -> Option<fleetd_bones::kernel::Wants> {
    let wake = Arc::clone(wake);
    Some(Box::new(move |trigger| hold(&wake).wants(trigger)))
}

struct Shared {
    global: PathBuf,
    state_root: PathBuf,
    chat_dir: Option<PathBuf>,
    seams: Seams,
    doors: MoodDoors,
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
    fn seat_report_files(&self, seat: &str) -> Vec<Input> {
        let dir = self.global.join(".state").join("seat-mood");
        let state = self.global.join(".state");
        let key = seat.to_lowercase();
        vec![Input::File(dir.join(format!("{key}.json"))), Input::File(dir.join(format!("{key}.asked"))),
             Input::File(dir.join(format!("{key}.measured"))), Input::File(state.join("seat-mood.jsonl")),
             Input::File(crate::lifecycle::rest_path(&self.global, seat)),
             Input::File(crate::record::archive_path(&self.global, seat)),
             Input::File(state.join(crate::walldoor::RECORD))]
    }

    /// The shared state `mount` and the sub tests build alike: every cache cold, the routes lock free.
    fn new(global: &Path, state_root: &Path, chat_dir: Option<&Path>, seams: Seams, doors: MoodDoors) -> Shared {
        Shared {
            global: global.to_path_buf(),
            state_root: state_root.to_path_buf(),
            chat_dir: chat_dir.map(Path::to_path_buf),
            selfchecks: Mutex::new(SelfCheckCache::default()),
            seams,
            doors,
            state: Mutex::new(MoodState::default()),
            cache: Mutex::new(MoodCache::default()),
            owned_cache: Mutex::new(OwnedCache::default()),
            friction_cache: Mutex::new(FrictionCache::default()),
            asked_cures: Mutex::new(BTreeSet::new()),
            last_shown: Mutex::new(BTreeMap::new()),
            routes: Mutex::new(()),
        }
    }

    fn now(&self, seat: &str) -> String { crate::record::current_name(&self.global, &self.state_root, seat.to_owned()) }

    /// The rows of [`ROUTES`], a seat's under the name it has now: a rename makes no standing blocker news. A sent ask's
    /// keys ([`ASK_SENT`]) stay as they are: what closes it looks for the name its row says.
    fn kept_routes(&self) -> Map<String, Value> {
        let (mut rows, mut former) = (Map::new(), Vec::new());
        for (key, row) in read_rows(&self.global, ROUTES) {
            let (head, seat) = key.split_at(key.rfind(['/', ':']).map_or(0, |at| at + 1));
            let now = if head.contains("pain:") || head == ASK_SENT { seat.to_owned() } else { self.now(seat) };
            if now == seat { rows.insert(key, row); continue; }
            // A comment's cause holds the seat in small letters ([`cause_key_for`]).
            former.push((if head.starts_with(COMMENT_KEY) { format!("{head}{}", now.to_lowercase()) } else { format!("{head}{now}") }, row));
        }
        for (key, row) in former { rows.entry(key).or_insert(row); }
        rows
    }

    #[allow(clippy::too_many_arguments)]
    fn route(&self, tag: &str, kind: &str, name: &str, words: &str, at: f64, to: &Result<String, String>, body: &str) -> Result<bool, String> {
        let (Ok(to), Some(tell)) = (to, &self.seams.tell) else { return Ok(false) };
        let _held = hold(&self.routes);
        let who = if kind == "pain" { format!("pain:{name}") } else { self.now(name) };
        let mut rows = self.kept_routes();
        if rows.get(&who).and_then(|r| r["words"].as_str()) == Some(words) {
            return Ok(false);
        }
        let ms = (at * 1000.0) as i64;
        tell(to, &format!("[{tag}] @{to} seat mood: {body}"), &format!("mood/{kind}/{name}/{ms}"))?;
        rows.insert(who, json!({"words": words, "at_ms": ms, "to": to}));
        write_rows(&self.global, ROUTES, &rows).map(|_| true)
    }

    /// Tell the seat, once per row, which row and owner has what it reported.
    fn reply(&self, seat: &str, id: &str, owner: &str) -> Result<(), String> {
        let Some(tell) = self.seams.tell.as_ref().filter(|_| owner != seat && on(&self.seams.setting, "alive.mood")) else { return Ok(()) };
        let _held = hold(&self.routes);
        let mut rows = self.kept_routes();
        let Some(entry) = rows.get_mut(seat).filter(|r| r["row"] != id) else { return Ok(()) };
        let words = entry["words"].as_str().unwrap_or_default();
        tell(seat, &format!("[FYI] @{seat} what you reported ({words}) has an owner: {id} (@{owner})"),
             &format!("mood/reply/{seat}/{}/{id}/{owner}", entry["at_ms"]))?;
        entry["row"] = json!(id);
        write_rows(&self.global, ROUTES, &rows)
    }

    fn forget_routes(&self, st: &MoodState, open_rows: Option<&Union>) -> Result<(), String> {
        let cleared_asks: Vec<String> = {
            let _held = hold(&self.routes);
            let rows = self.kept_routes();
            rows.keys()
                .filter_map(|who| who.strip_prefix(ASK_SENT))
                .filter(|seat| !st.ask_stale.iter().any(|a| a.seat.eq_ignore_ascii_case(seat)))
                .map(str::to_owned)
                .collect()
        };
        let mut close_errs = Vec::new();
        let mut failed_asks = BTreeSet::new();
        for seat in &cleared_asks {
            let why = format!("@{seat} mood arrived or seat is no longer ask-stale");
            if let Err(e) = self.close_ask_reminders(seat, None, &why) {
                failed_asks.insert(seat.to_lowercase());
                close_errs.push(format!("{ASK_SENT}{seat}: {e}"));
            }
        }
        let write_res = {
            let _held = hold(&self.routes);
            let mut rows = self.kept_routes();
            let before = rows.len();
            rows.retain(|who, _| {
                if let Some(slug) = who.strip_prefix("pain:") {
                    return st.pain_seats.contains_key(slug);
                }
                if who.starts_with(RING_KEY) {
                    return true;
                }
                if who.starts_with(ROW_WORDS) {
                    // What a row was routed with outlives the report: without it an old row would own the seat's next blocker.
                    return true;
                }
                if let Some(rest) = who.strip_prefix(COMMENT_KEY) {
                    // Keep one-comment-per-cause dedup while the target row is open (or when rows weren't loaded this pass).
                    return open_rows.is_none_or(|u| {
                        let id = rest.split_once(':').map_or(rest, |(id, _)| id);
                        u.get(id).is_some_and(|r| {
                            let state = r.get("state").or_else(|| r.get("status")).and_then(Value::as_str).unwrap_or("");
                            !CLOSED.contains(&state)
                        })
                    });
                }
                if let Some(seat) = who.strip_prefix(ASK_SENT) {
                    return st.ask_stale.iter().any(|a| a.seat.eq_ignore_ascii_case(seat))
                        || failed_asks.contains(&seat.to_lowercase());
                }
                // Halfway through a rename its mood file may still have the old name.
                st.flagged.iter().map(|f| &f.seat).chain(st.low_ratings.iter().map(|l| &l.seat)).any(|seat| self.now(seat) == *who)
            });
            if rows.len() == before { Ok(()) } else { write_rows(&self.global, ROUTES, &rows) }
        };
        if !close_errs.is_empty() {
            return Err(close_errs.join("; "));
        }
        write_res
    }

    fn comment_cause(&self, row_id: &str, cause_key: &str, text: &str) -> Result<(), String> {
        let Some(comment) = self.doors.comment_row.as_ref() else { return Ok(()) };
        let key = format!("{COMMENT_KEY}{row_id}:{cause_key}");
        {
            let _held = hold(&self.routes);
            if self.kept_routes().contains_key(&key) {
                return Ok(());
            }
        }
        comment(row_id, text)?;
        let _held = hold(&self.routes);
        let mut rows = self.kept_routes();
        rows.insert(key, json!({"row": row_id, "cause": cause_key, "text": text}));
        write_rows(&self.global, ROUTES, &rows)
    }

    fn record_ask_recipient(&self, seat: &str, to: &str) -> Result<(), String> {
        let key = format!("{ASK_SENT}{}", seat.to_lowercase());
        let _held = hold(&self.routes);
        let mut rows = self.kept_routes();
        let mut list: Vec<String> = rows
            .get(&key)
            .and_then(|v| v.get("to"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if list.iter().any(|r| r.eq_ignore_ascii_case(to)) {
            return Ok(());
        }
        list.push(to.to_owned());
        rows.insert(key, json!({"to": list}));
        write_rows(&self.global, ROUTES, &rows)
    }

    fn close_ask_reminders(&self, seat: &str, extra_recipient: Option<&str>, why: &str) -> Result<(), String> {
        let Some(closer) = self.doors.close_mood_ask.as_ref() else { return Ok(()) };
        let key = format!("{ASK_SENT}{}", seat.to_lowercase());
        let mut recipients: Vec<String> = {
            let _held = hold(&self.routes);
            self.kept_routes()
                .get(&key)
                .and_then(|v| v.get("to"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        };
        if let Some(extra) = extra_recipient.filter(|s| !s.is_empty() && *s != "unowned") {
            if !recipients.iter().any(|r| r.eq_ignore_ascii_case(extra)) {
                recipients.push(extra.to_owned());
            }
        }
        if recipients.is_empty() {
            return Ok(());
        }
        let mut closed = Vec::new();
        let mut failed = Vec::new();
        for recipient in &recipients {
            match closer(recipient, seat, why) {
                Ok(()) => closed.push(recipient.clone()),
                Err(e) => failed.push(format!("@{recipient}: {e}")),
            }
        }
        if !closed.is_empty() {
            let _held = hold(&self.routes);
            let mut rows = self.kept_routes();
            if let Some(remaining) = rows.get(&key).and_then(|v| v.get("to")).and_then(Value::as_array) {
                let left: Vec<String> = remaining
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|r| !closed.iter().any(|c| c.eq_ignore_ascii_case(r)))
                    .map(str::to_owned)
                    .collect();
                if left.is_empty() {
                    rows.remove(&key);
                } else {
                    rows.insert(key, json!({"to": left}));
                }
                let _ = write_rows(&self.global, ROUTES, &rows);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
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

    fn open_rows(&self, rows: &Union) -> Union {
        hold(&self.owned_cache).open(rows)
    }

    fn owned_seat(&self, rows: &Union, seat: &str) -> Option<(String, String)> {
        let open = self.open_rows(rows);
        hold(&self.owned_cache).lookup(rows, Owned::Seat, seat, || owned_for_seat(&open, seat))
    }

    /// The seat's ref row for this report.
    fn owned_seat_for(&self, rows: &Union, seat: &str, blocker: Option<&str>) -> Option<(String, String)> {
        let first = self.owned_seat(rows, seat)?;
        let Some(words) = blocker else { return Some(first) };
        let _held = hold(&self.routes);
        let mut kept = self.kept_routes();
        let pains = pains_of(words);
        let other = |id: &str| {
            kept_words(&kept, seat, id).is_some_and(|w| w != words && !pains_of(w).iter().any(|p| pains.contains(p)))
        };
        let found = if other(&first.0) { owned_for_seat_where(&self.open_rows(rows), seat, |id| !other(id))? } else { first };
        let key = format!("{ROW_WORDS}{}{ROW_WORDS_SEP}{seat}", found.0);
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
            let open = self.open_rows(rows);
            pains.iter().find_map(|p| {
                hold(&self.owned_cache).lookup(rows, Owned::Pain, &format!("{}\u{1}{p}", project.unwrap_or_default()),
                                               || owned_for_pain_in(&open, p, project))
            })
        })
    }

    /// [`Shared::owned_mood`], else a row naming the pain that `debtor`, who owes the blocker's obligation, owns or
    /// filed, in any project: a keeper of agents answers for another project's seat with a row of its own project.
    fn owned_blocker(&self, rows: &Union, seat: &str, blocker: Option<&str>, pains: &[String], debtor: &str) -> Option<(String, String)> {
        self.owned_named(rows, blocker).or_else(|| self.owned_mood(rows, seat, blocker, pains)).or_else(|| {
            let open = self.open_rows(rows);
            let theirs = |r: &Map<String, Value>| ["owner", "by"].iter().any(|k| r.get(*k).and_then(Value::as_str) == Some(debtor));
            pains.iter().find_map(|p| {
                let mood_ref = format!("mood:{p}");
                hold(&self.owned_cache).lookup(rows, Owned::Pain, &format!("\u{2}{debtor}\u{1}{p}"), || {
                    open.iter().find(|(_, r)| theirs(r) && has_ref(r, &mood_ref))
                        .map(|(id, r)| (id.clone(), r.get("owner").and_then(Value::as_str).unwrap_or("").to_owned()))
                })
            })
        })
    }

    fn owned_named(&self, rows: &Union, words: Option<&str>) -> Option<(String, String)> {
        let Some(words) = words else { return None };
        let open = self.open_rows(rows);
        let named = fleetd_infra::taskid::extract_task_ids(words, false);
        hold(&self.owned_cache).lookup(rows, Owned::Named, &format!("\u{3}{words}"), || {
            named.iter().find_map(|id| {
                open.get(id).map(|r| r.as_ref()).filter(|r| is_open_owned(r))
                    .map(|r| (id.clone(), r.get("owner").and_then(Value::as_str).unwrap_or("").to_owned()))
            })
        })
    }

    /// Whether `seat` was already told a row has these words ([`Shared::reply`]).
    fn had_row(&self, seat: &str, words: &str) -> bool {
        let _held = hold(&self.routes);
        self.kept_routes().get(seat).is_some_and(|r| r["words"].as_str() == Some(words) && r["row"].is_string())
    }

    /// `to` is the keeper [`route`] would tell. Where no keeper resolves, or no chat door is bound, [`route`] tells
    /// nobody and writes nothing, so no hour is spent on a ring that was never sent: this returns false and the next
    /// pass tries again once a keeper or a door is there.
    fn ring_held(&self, seat: &str, pains: &[String], at: f64, to: &Result<String, String>) -> bool {
        if pains.is_empty() || to.is_err() || self.seams.tell.is_none() {
            return false;
        }
        let _held = hold(&self.routes);
        let rows = self.kept_routes();
        let key = format!("{RING_KEY}{}", self.now(seat));
        let mut sorted: Vec<String> = pains.to_vec();
        sorted.sort();
        rows.get(&key).is_some_and(|r| {
            let last = r["at_ms"].as_i64().unwrap_or(0) as f64 / 1000.0;
            let had: Vec<String> = r["pains"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            at - last < RING_HOURLY_S && had == sorted
        })
    }

    fn ring_mark(&self, seat: &str, pains: &[String], at: f64, to: &Result<String, String>) {
        if pains.is_empty() || to.is_err() || self.seams.tell.is_none() {
            return;
        }
        let _held = hold(&self.routes);
        let mut rows = self.kept_routes();
        let key = format!("{RING_KEY}{}", self.now(seat));
        let mut sorted: Vec<String> = pains.to_vec();
        sorted.sort();
        rows.insert(key, json!({"at_ms": (at * 1000.0) as i64, "pains": sorted}));
        let _ = write_rows(&self.global, ROUTES, &rows);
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
        let open = self.open_rows(rows);
        for project in scopes {
            let found = hold(&self.owned_cache).lookup(rows, Owned::Pain,
                &format!("{}\u{1}{slug}", project.unwrap_or_default()),
                || owned_for_pain_in(&open, slug, project));
            if found.is_some() {
                return found;
            }
        }
        None
    }

    /// Whom to ask about a cure now, as `(slug, seat, cure sha)`, and what did not read. A seat is asked when a commit
    /// that closed its pain's row is in the live release and was not in the one live when the seat last named the pain.
    fn cure_asks(&self, st: &MoodState, rows: &Union, live: &str, live_at: f64) -> (Vec<(String, String, String)>, Vec<String>) {
        let releases = match kept_releases(&self.global, &self.seams.setting) {
            Ok(releases) => releases,
            Err(e) => return (Vec::new(), vec![format!("mood-cure: kept releases did not read, nothing is asked: {e}")]),
        };
        let (mut asks, mut unread) = (Vec::new(), Vec::new());
        for (slug, seats) in &st.pain_seats {
            let cures = hold(&self.owned_cache).cures(rows, slug, (live, live_at));
            for seat in seats {
                let Some(&named) = st.pain_named.get(&(slug.clone(), seat.clone())).filter(|named| **named < live_at) else { continue };
                let Some(before) = release_before(&releases, live, named) else { continue };
                for (repo, sha) in &cures {
                    // A checkout that does not know the live release holds another project's commit: not in it.
                    match release_holds(repo, sha, live) {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(e) if is_unknown_git_object(repo, &e) => continue,
                        Err(e) => {
                            unread.push(format!("mood-cure/{slug}: whether {live} held {sha} did not read, nothing is asked: {e}"));
                            break;
                        }
                    }
                    match release_holds(repo, sha, before) {
                        Ok(true) => continue,
                        Ok(false) => asks.push((slug.clone(), seat.clone(), sha.clone())),
                        Err(e) => unread.push(format!("mood-cure/{slug}: whether {before} held {sha} did not read, nothing is asked: {e}")),
                    }
                    break;
                }
            }
        }
        (asks, unread)
    }

    /// The seat's latest check-in report and whether it is stale, with no `read_dir` over unrelated seats: a report
    /// older than 24 h (`mood::FRESH_S`) is fresh while a measured reading inside the bound stands in for it.
    fn seat_report_state(&self, seat: &str, now: f64) -> Option<(Report, bool)> {
        let fresh_s = crate::mood::FRESH_S;
        let levels = default_measured_levels();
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

    fn project_checkout(&self, seat: &str) -> Option<PathBuf> {
        let record = crate::record::record_read(&self.state_root, seat).ok().flatten()?;
        let field = |key: &str| record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let by_name = |project: &str| crate::duty::project_repo_from_global(&self.global, project).ok().flatten();
        if let Some(project) = field("project") {
            if let Some(path) = by_name(&project) { return Some(path); }
        }
        if let Some(room) = field("room") {
            if let Some(key) = crate::duty::project_key_from_global(&self.global, &room).ok().flatten() {
                if let Some(path) = by_name(&key) { return Some(path); }
            }
        }
        let worktree = field("worktree")?;
        let fold = &self.seams.setting;
        let setting = |key: &str| { let v = fold(key); (!v.is_null()).then_some(v) };
        let realms = crate::realms::Realms { global: &self.global, state_root: &self.state_root,
            chat_dir: self.chat_dir.as_deref(), setting: &setting, now: fleetd_infra::time::now_epoch() };
        realms.project_at(Path::new(&worktree)).and_then(|project| by_name(&project))
    }

    fn trouble_keeper(&self, seat: &str, asks: &[String], now: f64) -> Option<String> {
        if asks.is_empty() { return None; }
        let root = self.project_checkout(seat)?;
        let fold = &self.seams.setting;
        let setting = |key: &str| { let v = fold(key); (!v.is_null()).then_some(v) };
        let realms = crate::realms::Realms { global: &self.global, state_root: &self.state_root,
            chat_dir: self.chat_dir.as_deref(), setting: &setting, now };
        let ask_refs: Vec<&str> = asks.iter().map(String::as_str).collect();
        realms.kept(ask_refs.iter().copied(), Some(root.as_path())).ok().map(|(seat, _)| seat)
            .filter(|keeper| !keeper.eq_ignore_ascii_case(seat))
    }

    fn pain_keeper(&self, slug: &str, seats: &[String], now: f64) -> Option<String> {
        let mut checkouts = BTreeSet::new();
        for seat in seats {
            checkouts.insert(self.project_checkout(seat)?);
        }
        if checkouts.len() != 1 { return None; }
        let root = checkouts.into_iter().next()?;
        let fold = &self.seams.setting;
        let setting = |key: &str| { let v = fold(key); (!v.is_null()).then_some(v) };
        let realms = crate::realms::Realms { global: &self.global, state_root: &self.state_root,
            chat_dir: self.chat_dir.as_deref(), setting: &setting, now };
        realms.kept([slug], Some(root.as_path())).ok().map(|(seat, _)| seat)
    }

    fn seat_is_low(&self, seat: &str, now: f64) -> bool {
        let s = &self.seams.setting;
        let unhappy: BTreeSet<String> = crate::mood::UNHAPPY_WORDS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
        let low_bar = num(s, "mood.obligation_low_rating", LOW_RATING) as i64;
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
            let known: Vec<String> = KNOWN_PAINS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
            let pains = extract_pains(&r, &known);
            (r.blocker.is_some() || !pains.is_empty())
                && !owes_nobody(r.rating, &pains)
                && blocker_current(&self.global, s, seat, r.at, now, crate::mood::FRESH_S)
        })
    }

    /// Whether `seat` posted a self-check in a room within `mood.selfcheck_answers_s`: it says how the seat is, so its mood
    /// asks count as answered. The rooms are read at most once a minute, only for a seat that would be reported; settled
    /// rooms serve from `SelfCheckCache` (0 B read) and appended rooms read O(delta) bytes; a room that does not read
    /// answers nothing, so the seat is reported.
    fn said_itself(&self, seat: &str, now: f64) -> bool {
        let span = 7200.0_f64;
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
        const UNANSWERED_ASKS_BAR: usize = 2;
        let stale_s = checkin_stale_s(s);
        let ask_bar = UNANSWERED_ASKS_BAR;
        let levels = default_measured_levels();
        let state_dir = self.global.join(".state");
        let mdir = state_dir.join("seat-mood");
        let mut cache = hold(&self.cache);
        let live = cache
            .raw_measured_direct(&mdir, seat)
            .and_then(|m| levels.get(&m.state).map(|_| m))
            .is_some_and(|m| now - m.at <= LIVE_MEASURED_S);
        if !live {
            return false;
        }
        let working = cache
            .raw_measured_direct(&mdir, seat)
            .is_some_and(|m| measured_working_reading(s, m.cause.as_deref(), m.at, now));
        let bar = if working {
            3_usize.max(ask_bar)
        } else {
            ask_bar
        };
        let history = cache.checkins(&state_dir);
        let own = cache.own_report_direct(&mdir, seat);
        let entry = combine_latest(own, seat, &history);
        let checkin_at = real_checkin_at(entry.as_ref(), seat, &history);
        if !checkin_at.is_none_or(|c| now - c > stale_s) {
            return false;
        }
        let asks = cache.asked_times(&mdir, None, seat);
        let started_at = crate::record::record_read(&self.state_root, seat)
            .ok().flatten()
            .and_then(|rec| rec.get("started_at").and_then(Value::as_f64))
            .filter(|t| *t > 0.0);
        let bound = rest_at(&self.global, seat).into_iter().chain(started_at).max_by(f64::total_cmp);
        let unanswered = asks.iter()
            .filter(|a| checkin_at.is_none_or(|c| **a > c) && bound.is_none_or(|r| **a > r))
            .count();
        drop(cache);
        unanswered >= bar && !self.said_itself(seat, now)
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

    /// [`Self::owned_info`] for a seat's own report: when its ref row was passed by for another blocker, name that row.
    fn owned_info_seat(&self, found: &Result<Option<(String, String)>, String>, rows: Option<&Result<Union, String>>, seat: &str) -> String {
        if let (Ok(None), Some(Ok(rows))) = (found, rows) {
            if let Some((id, owner)) = self.owned_seat(rows, seat) {
                let _held = hold(&self.routes);
                if let Some(words) = kept_words(&self.kept_routes(), seat, &id) {
                    let words: String = words.chars().take(80).collect();
                    return format!("{id} (@{owner}) has an earlier one: {words}; this one has no row");
                }
            }
        }
        self.owned_info(found.clone())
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
    cure_unread: bool,
}

impl Sub {
    /// Open a seat's own mood obligation.
    fn open_for(&self, ob: Obligation, wake: &Arc<Mutex<RowWake>>, found: &Result<Option<(String, String)>, String>) -> Result<bool, String> {
        let wants = waking(wake);
        if matches!(found, Ok(None)) { self.opener.obligate_over_discharged(ob, wants) } else { self.opener.obligate_waking(ob, wants) }
    }

    fn key_with_context(&self, st: &MoodState) -> KeyContext {
        const OBLIGATION_SEATS: usize = 3;
        let pains: Vec<(String, usize)> = st.pain_seats.iter().filter(|(_, v)| v.len() >= OBLIGATION_SEATS).map(|(k, v)| (k.clone(), v.len())).collect();
        let mut lows: Vec<(String, i64)> = st.low_ratings.iter().map(|l| (l.seat.clone(), l.rating)).collect();
        lows.sort();
        let mut flagged: Vec<(String, Vec<String>, Option<String>, bool)> = st.flagged.iter()
            .map(|f| (f.seat.clone(), f.pains.clone(), f.blocker.clone().or_else(|| f.why.clone()), owes_nobody(f.rating, &f.pains))).collect();
        flagged.sort();
        let mut asks: Vec<(String, usize, i64)> = st.ask_stale.iter().map(|a| (a.seat.clone(), a.unanswered, occasion_ms(a.occasion))).collect();
        asks.sort();
        let mut cured: Vec<(String, String)> = Vec::new();
        let mut rel_opt: Option<Option<(String, f64)>> = None;
        let mut rows_opt: Option<Result<Union, String>> = None;
        let mut cure_unread = false;
        if !st.pain_seats.is_empty() {
            let rel = live_release(&self.shared.global, &self.shared.seams.setting);
            if let Some((rel_commit, rel_at)) = &rel {
                let rows = self.shared.rows();
                match &rows {
                    Ok(rows_ref) => {
                        let (asks, unread) = self.shared.cure_asks(st, rows_ref, rel_commit, *rel_at);
                        if !unread.is_empty() {
                            cure_unread = true;
                        }
                        for (slug, _, _) in asks {
                            cured.push((slug, rel_commit.clone()));
                        }
                    }
                    Err(_) => {
                        cure_unread = true;
                    }
                }
                rows_opt = Some(rows);
            }
            rel_opt = Some(rel);
        }
        cured.sort();
        cured.dedup();
        KeyContext {
            key: format!("{pains:?}|{lows:?}|{flagged:?}|{asks:?}|{cured:?}|{}", on(&self.shared.seams.setting, "alive.mood")),
            rel: rel_opt,
            rows: rows_opt,
            cure_unread,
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
        const OBLIGATION_SEATS: usize = 3;
        let mut failed = Vec::new();
        let low_seats: BTreeSet<&str> = st.low_ratings.iter().map(|l| l.seat.as_str()).collect();
        let has_pains_bar = st.pain_seats.values().any(|v| v.len() >= OBLIGATION_SEATS);
        let has_flagged = st.flagged.iter().any(|f| !low_seats.contains(f.seat.as_str()));
        let keeper = (!st.low_ratings.is_empty() || has_flagged || !st.ask_stale.is_empty() || has_pains_bar)
            .then(|| self.shared.keeper_of_agents(now))
            .flatten();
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
        // A pain several agents name ends by their check-ins (each appends to the history) or an owned row (the union's
        // own files), so it reads those and not the folder: [`MEASURED`] writes there woke it 683 times in 63 minutes.
        let pain_inputs = || {
            let mut inputs = vec![Input::File(self.shared.global.join(".state").join("seat-mood.jsonl"))];
            inputs.extend(self.shared.doors.rows_watch.iter().flatten().cloned().map(Input::File));
            inputs
        };
        let seat_inputs = |seat: &str| {
            let mut inputs = self.shared.seat_report_files(seat);
            inputs.extend(self.shared.doors.rows_watch.iter().flatten().cloned().map(Input::File));
            inputs
        };
        let deadline = at + Duration::from_secs(86_400);
        // The tell goes to the obligation's owner; an unowned obligation tells nobody and its why says so.
        let open_rows = rows.as_ref().and_then(|r| r.as_ref().ok());
        if let Err(e) = self.shared.forget_routes(st, open_rows) {
            failed.push(format!("{ROUTES}: {e}"));
        }
        let owner_name = |owner: &Result<String, String>| owner.clone().unwrap_or_else(|_| "unowned".into());
        let unowned_why = |owner: &Result<String, String>| owner.as_ref().err().map(|why| format!("; unowned: {why}")).unwrap_or_default();
        let unowned_hint = |found: &Result<Option<(String, String)>, String>, seat: &str| {
            if matches!(found, Ok(None)) { format!(" (a row with --ref mood:{seat} owns it)") } else { String::new() }
        };
        for (slug, seats) in st.pain_seats.iter().filter(|(_, v)| v.len() >= OBLIGATION_SEATS) {
            let found = match rows.as_ref() {
                Some(Ok(r)) => Ok(self.shared.owned_pain_for(r, slug, seats)),
                Some(Err(e)) => Err(e.clone()),
                None => Err("no task union is bound here".into()),
            };
            let info = self.shared.owned_info(found.clone());
            let target = self.shared.pain_keeper(slug, seats, now)
                .or_else(|| keeper.clone())
                .map_or_else(|| fleet.clone(), Ok);
            let mut sorted = seats.clone();
            sorted.sort();
            let why = format!("pain:{slug} named by {} seats ({}); {info}{}", seats.len(), sorted.join(", "), unowned_why(&target));
            let (shared, slug_d) = (Arc::clone(&self.shared), slug.clone());
            // Its end by a row is a row that names the pain: `mood:<slug>`, or the word in a ref or the title.
            let wake = RowWake::new(&self.shared, slug, std::slice::from_ref(slug));
            let wake_d = Arc::clone(&wake);
            let ob = Obligation {
                id: format!("{PREFIX_PAIN}{slug}"), owner: owner_name(&target), deadline,
                remedy: REMEDY.into(), args: json!({"slug": slug, "seats": seats, "lead": target.as_ref().ok()}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: pain_inputs(),
                discharge: Box::new(move |t| {
                    let rows = hold(&wake_d).rows(&shared);
                    let st = shared.refresh(crate::bodies::epoch(t));
                    let seats = st.pain_seats.get(&slug_d).map(Vec::as_slice).unwrap_or(&[]);
                    if let Ok(Some((id, owner))) = rows.map(|r| shared.owned_pain_for(&r, &slug_d, seats)) {
                        return Ok(Some(format!("owned row exists: {id} (@{owner})")));
                    }
                    let cur = seats.len();
                    Ok((cur < OBLIGATION_SEATS).then(|| format!("fewer than {OBLIGATION_SEATS} seats name pain:{slug_d} ({cur} seats)")))
                }),
            };
            let body = format!("pain:{slug} named by {} seats ({}); {info}. Obligation {PREFIX_PAIN}{slug}", seats.len(), sorted.join(", "));
            if let Err(e) = self.opener.obligate_waking(ob, waking(&wake)).and_then(|_| self.shared.route("ACT", "pain", slug, slug, now, &target, &body)) {
                failed.push(format!("{PREFIX_PAIN}{slug}: {e}"));
            } else if let Ok(Some((ref row_id, _))) = found {
                let text = format!("mood: pain:{slug} named by {} seats ({})", seats.len(), sorted.join(", "));
                if let Err(e) = self.shared.comment_cause(row_id, &format!("pain:{slug}"), &text) {
                    failed.push(format!("{PREFIX_PAIN}{slug} comment {row_id}: {e}"));
                }
            }
        }
        for low in st.low_ratings.iter().filter(|l| !self.shared.cannot_answer(&l.seat, now)) {
            let found = match rows.as_ref() {
                Some(Ok(r)) => Ok(self.shared.owned_mood(r, &low.seat, low.blocker.as_deref(), &low.pains)),
                Some(Err(e)) => Err(e.clone()),
                None => Err("no task union is bound here".into()),
            };
            let info = format!("{}{}", self.shared.owned_info_seat(&found, rows.as_ref(), &low.seat), unowned_hint(&found, &low.seat));
            let reason = low.blocker.clone().or_else(|| low.why.clone()).unwrap_or_else(|| "no reason".into());
            let lead = self.shared.seat_owner(&low.seat, now);
            let asks = trouble_asks(low.blocker.as_deref(), low.why.as_deref(), &low.pains);
            let owner = self.shared.trouble_keeper(&low.seat, &asks, now)
                .or_else(|| keeper.clone().filter(|k| !k.eq_ignore_ascii_case(&low.seat)))
                .map_or_else(|| lead.clone(), Ok);
            let to = self.shared.hearer(&found, &low.seat, &owner);
            let why = format!("@{} rated {}/5 ({reason}); {info}{}", low.seat, low.rating, unowned_why(&owner));
            let (shared, seat_d, blocker_d, pains_d) = (Arc::clone(&self.shared), low.seat.clone(), low.blocker.clone(), low.pains.clone());
            let wake = RowWake::new(&self.shared, &low.seat, &low.pains);
            let wake_d = Arc::clone(&wake);
            let ob = Obligation {
                id: format!("{PREFIX_LOW}{}", low.seat), owner: owner_name(&owner),
                deadline: at + Duration::from_secs(HELPER_WAIT_S),
                remedy: REMEDY.into(), args: json!({"seat": low.seat, "rating": low.rating, "pains": low.pains, "lead": lead.as_ref().ok()}), why,
                keep_breached: true, revisable: None, inputs: seat_inputs(&low.seat),
                discharge: Box::new(move |t| {
                    let now = crate::bodies::epoch(t);
                    if held_aside(&shared.global, &seat_d, now) {
                        return Ok(Some(format!("@{seat_d} rests or is retired")));
                    }
                    if shared.seat_is_low(&seat_d, now) {
                        return Ok(None);
                    }
                    if shared.seams.rows.is_some() {
                        let rows = hold(&wake_d).rows(&shared)?;
                        if shared.owned_mood(&rows, &seat_d, blocker_d.as_deref(), &pains_d).is_some() {
                            return Ok(None);
                        }
                    }
                    Ok(Some(format!("@{seat_d} rates itself better and no open cure row remains")))
                }),
            };
            let body = format!("@{} rated {}/5 ({reason}); {info}. Obligation {PREFIX_LOW}{}", low.seat, low.rating, low.seat);
            if let Err(e) = self.open_for(ob, &wake, &found).and_then(|_| self.shared.route("ACT", "low", &low.seat, &reason, low.at, &to, &body)) {
                failed.push(format!("{PREFIX_LOW}{}: {e}", low.seat));
            } else if let Ok(Some((ref row_id, _))) = found {
                let cause = cause_key_for(&low.seat, &low.pains);
                let text = format!("mood: @{} rated {}/5 ({reason})", low.seat, low.rating);
                if let Err(e) = self.shared.comment_cause(row_id, &cause, &text) {
                    failed.push(format!("{PREFIX_LOW}{} comment {row_id}: {e}", low.seat));
                }
            }
        }
        // A fresh check-in carrying a blocker or a pain slug opens an obligation on the lead even under the N-seat
        // bar and over the low-rating bar (a low rating already has mood-low/<seat>; it is not said twice).
        for f in st.flagged.iter().filter(|f| !low_seats.contains(f.seat.as_str())) {
            let seat_d = f.seat.clone();
            let pains_d = f.pains.clone();
            let reason = f.blocker.clone().or_else(|| f.why.clone()).unwrap_or_else(|| "no reason".into());
            let said = pains_of(&reason);
            let unsaid: Vec<String> = f.pains.iter().filter(|p| !said.contains(p)).map(|p| format!("pain:{p}")).collect();
            let pain_txt = if unsaid.is_empty() { String::new() } else { format!("; {}", unsaid.join(", ")) };
            let lead = self.shared.seat_owner(&f.seat, now);
            let asks = trouble_asks(f.blocker.as_deref(), f.why.as_deref(), &f.pains);
            let owner = self.shared.trouble_keeper(&f.seat, &asks, now)
                .or_else(|| keeper.clone().filter(|k| !k.eq_ignore_ascii_case(&f.seat)))
                .map_or_else(|| lead.clone(), Ok);
            let debtor = owner_name(&owner);
            let owned = match rows.as_ref() {
                Some(Ok(r)) => Ok(self.shared.owned_blocker(r, &seat_d, f.blocker.as_deref(), &pains_d, &debtor)),
                Some(Err(e)) => Err(e.clone()),
                None => Err("no task union is bound here".into()),
            };
            let info = format!("{}{}", self.shared.owned_info_seat(&owned, rows.as_ref(), &seat_d), unowned_hint(&owned, &seat_d));
            let to = self.shared.hearer(&owned, &f.seat, &owner);
            let why = format!("@{} check-in carries a blocker or pain ({reason}{pain_txt}); {info}{}", f.seat, unowned_why(&owner));
            let shared = Arc::clone(&self.shared);
            let blocker_d = f.blocker.clone();
            let wake = RowWake::new(&self.shared, &f.seat, &f.pains);
            let wake_d = Arc::clone(&wake);
            let ob = Obligation {
                id: format!("{PREFIX_BLOCKER}{}", f.seat), owner: owner_name(&owner), deadline,
                remedy: REMEDY.into(), args: json!({"seat": f.seat, "rating": f.rating, "pains": f.pains, "lead": owner.as_ref().ok()}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: seat_inputs(&seat_d),
                discharge: Box::new(move |t| {
                    let read = hold(&wake_d).rows(&shared);
                    if let Ok(rows) = read {
                        let words = shared.blocker_now(&seat_d, crate::bodies::epoch(t), blocker_d.as_deref());
                        if let Some((id, owner)) = shared.owned_blocker(&rows, &seat_d, words.as_deref(), &pains_d, &debtor) {
                            shared.reply(&seat_d, &id, &owner)?;
                            return Ok(Some(format!("owned row exists: {id} (@{owner})")));
                        }
                    }
                    Ok((!shared.seat_is_flagged(&seat_d, crate::bodies::epoch(t)))
                        .then(|| format!("@{seat_d}'s check-in no longer carries a blocker or pain")))
                }),
            };
            let news = owes_nobody(f.rating, &f.pains);
            let named = match rows.as_ref() {
                Some(Ok(r)) => self.shared.owned_named(r, f.blocker.as_deref()).is_some(),
                _ => false,
            };
            let quiet = news || named;
            let ends = if quiet { String::new() } else { format!(". Obligation {PREFIX_BLOCKER}{}", f.seat) };
            let body = format!("@{} check-in carries a blocker or pain ({reason}{pain_txt}); {info}{ends}", f.seat);
            // A check-in whose row was already said to the seat owes nothing again, over a restart or the row's close.
            let had = matches!(owned, Ok(None)) && self.shared.had_row(&f.seat, &reason);
            let opened = if quiet || had { Ok(false) } else { self.open_for(ob, &wake, &owned) };
            if matches!(opened, Ok(true)) {
                self.opener.opened_since(&format!("{PREFIX_BLOCKER}{}", f.seat), fleetd_infra::time::safe_system_time(f.at));
            }
            let tag = if quiet { "FYI" } else { "ACT" };
            let routed = opened.and_then(|_| {
                if self.shared.ring_held(&f.seat, &f.pains, f.at, &to) {
                    return Ok(());
                }
                let r = self.shared.route(tag, "blocker", &f.seat, &reason, f.at, &to, &body);
                // The hour is spent only on a ring that went out: route also answers Ok when it told nobody
                // (no keeper, no door, or the same words already stood), and none of those may move the mark.
                if matches!(r, Ok(true)) {
                    self.shared.ring_mark(&f.seat, &f.pains, f.at, &to);
                }
                r.map(|_| ())
            });
            if let Err(e) = routed {
                failed.push(format!("{PREFIX_BLOCKER}{}: {e}", f.seat));
            } else if let Ok(Some((ref row_id, _))) = owned {
                let cause = cause_key_for(&f.seat, &f.pains);
                let text = format!("mood: @{} blocker ({reason}{pain_txt})", f.seat);
                if let Err(e) = self.shared.comment_cause(row_id, &cause, &text) {
                    failed.push(format!("{PREFIX_BLOCKER}{} comment {row_id}: {e}", f.seat));
                }
            }
        }
        let ask_stale: Vec<&AskStale> = st.ask_stale.iter().filter(|a| !self.shared.cannot_answer(&a.seat, now)
            && !self.shared.said_itself(&a.seat, now) && !self.shared.checked_in_since(&a.seat, a.occasion)).collect();
        let hears_ask = |seat: &str| keeper.clone().filter(|k| !k.eq_ignore_ascii_case(seat));
        for a in &ask_stale {
            let seat_d = a.seat.clone();
            let owner = hears_ask(&a.seat).map_or_else(|| self.shared.seat_owner(&a.seat, now), Ok);
            let why = format!("@{} is live but its mood check-in is stale; asked {} times, no answer{}", a.seat, a.unanswered, unowned_why(&owner));
            let shared = Arc::clone(&self.shared);
            let occasion = occasion_ms(a.occasion);
            let ob_id = format!("{PREFIX_ASK}{}/{}", a.seat, occasion);
            let lead_d = owner.as_ref().ok().cloned();
            let ob = Obligation {
                id: ob_id.clone(), owner: owner_name(&owner), deadline,
                remedy: REMEDY.into(), args: json!({"seat": a.seat, "unanswered": a.unanswered, "occasion": occasion, "lead": owner.as_ref().ok()}), why: why.clone(),
                keep_breached: false, revisable: None, inputs: vec![Input::Job(PROJECTION.into())],
                discharge: Box::new(move |t| {
                    if shared.seat_is_ask_stale(&seat_d, crate::bodies::epoch(t)) {
                        return Ok(None);
                    }
                    let done = format!("@{seat_d} answered its asks, its check-in is fresh, or it rests or is stopped");
                    shared.close_ask_reminders(&seat_d, lead_d.as_deref(), &done)?;
                    Ok(Some(done))
                }),
            };
            match self.opener.obligate(ob) {
                // One obligation per seat per spell; a later spell is a later occasion and reaches the lead the same
                // way, while the day-keyed ask row below still pages once a day for as long as it stands.
                Ok(true) => if let (Ok(lead), Some(tell)) = (&owner, &self.shared.seams.tell) {
                    if tell(lead, &format!("[ACT] @{lead} seat mood: {why}. Obligation {ob_id}"), &format!("mood/ask/{}/{}", a.seat, occasion)).is_ok() {
                        let _ = self.shared.record_ask_recipient(&a.seat, lead);
                    }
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
                let _ = self.shared.record_ask_recipient(&a.seat, &seat_lead);
                askrows.insert(a.seat.clone(), Value::String(day.clone()));
                askrows_dirty = true;
            }
        }
        if askrows_dirty {
            if let Err(e) = write_rows(&self.shared.global, ASKROWS, &askrows) {
                failed.push(e);
            }
        }
        if let (Some((rel_commit, rel_at)), Some(rows), Some(tell)) = (rel, rows.as_ref(), &self.shared.seams.tell) {
            let tpl = DEFAULT_RECHECK_MESSAGE;
            let rel_label: String = rel_commit.chars().take(10).collect();
            let (asks, unread) = match rows {
                Ok(rows) => self.shared.cure_asks(st, rows, &rel_commit, rel_at),
                Err(e) => (Vec::new(), vec![format!("mood-cure: the task record did not read, no cure is asked about: {e}")]),
            };
            failed.extend(unread);
            for (slug, seat, sha) in asks {
                let msg = tpl.replace("%(slug)s", &slug).replace("%(release)s", &rel_label);
                let cure: String = sha.chars().take(10).collect();
                let dedup = format!("mood-cure/{slug}/{seat}/{cure}");
                let fresh = hold(&self.shared.asked_cures).insert(dedup.clone());
                if fresh && tell(&seat, &format!("[ACT] @{seat} {msg}"), &dedup).is_err() {
                    hold(&self.shared.asked_cures).remove(&dedup);
                }
            }
        }
        let _ = now;
        failed
    }

    fn run_at(&mut self, now: f64, at: std::time::SystemTime) -> Outcome {
        let st = hold(&self.shared.state).clone();
        let ctx = self.key_with_context(&st);
        let alive = on(&self.shared.seams.setting, "alive.mood");
        if (!ctx.cure_unread || !alive || self.shared.seams.tell.is_none())
            && self.last_key.as_deref() == Some(ctx.key.as_str())
        {
            return Outcome::Unchanged;
        }
        self.last_key = Some(ctx.key);
        if !alive {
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
    /// When it last folded, and how the files that say something stood then.
    folded: Option<(std::time::Instant, Vec<(std::ffi::OsString, FileStamp)>)>,
}

/// How often a fold is made for nothing but measured readings: every agent's every answer writes one. A check-in,
/// an ask or the history is folded at once.
const MEASURED_EVERY: Duration = Duration::from_secs(10);

impl Projection {
    /// The history, each check-in and each asked mark, by stamp.
    fn said(&self) -> Vec<(std::ffi::OsString, FileStamp)> {
        let state = self.shared.global.join(".state");
        let entries = std::fs::read_dir(state.join("seat-mood")).into_iter().flatten().flatten();
        let said = entries.filter(|e| Path::new(&e.file_name()).extension().is_some_and(|x| x == "json" || x == "asked"));
        let history = ["seat-mood.jsonl", "seat-mood.jsonl.1"].map(|name| state.join(name));
        let mut said: Vec<_> = said.map(|e| e.path()).chain(history)
            .filter_map(|path| Some((path.file_name()?.to_owned(), FileStamp::from_meta(&std::fs::symlink_metadata(&path).ok()?)))).collect();
        said.sort_by(|a, b| a.0.cmp(&b.0));
        said
    }
}

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(num(&self.shared.seams.setting, "bones.poll_s", 60.0).max(1.0)));
        let said = self.said();
        if let Some((at, before)) = self.folded.as_ref().filter(|_| ctx.trigger.starts_with("dir:")) {
            let left = MEASURED_EVERY.saturating_sub(at.elapsed());
            if !left.is_zero() && *before == said {
                ctx.wake_in(left);
                return Outcome::Unchanged;
            }
        }
        self.folded = Some((std::time::Instant::now(), said));
        let st = self.shared.refresh(crate::bodies::epoch(ctx.now));
        // Print EVERY field the subscription's key reads (counts, pain seats, low ratings, flagged seats, unanswered
        // asks): a fold where only an omitted field moved once answered Unchanged and never woke `fire`.
        let rel = live_release(&self.shared.global, &self.shared.seams.setting).map(|(c, _)| c);
        let print = format!("{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{rel:?}", st.counts, st.pain_seats, st.low_ratings, st.flagged, st.ask_stale, st.fates);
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
        (Some(_), None, None) => {
            let model = get("model").unwrap_or("").to_lowercase();
            if model.starts_with("gemini") { "gemini".into() }
            else if model.starts_with("grok") { "grok".into() }
            else if model.starts_with("devin") { "devin".into() }
            else if model.starts_with("qwen") { "qwen4".into() }
            else if model.starts_with("claude") { "claude".into() }
            else if model.starts_with("gpt") || model.starts_with("codex") { "codex".into() }
            else { "unknown".into() }
        }
        _ => "unknown".into(),
    }
}

impl Shared {
    fn number(&self, st: &MoodState, now: f64) -> Value {
        const WINDOW_S: f64 = 86_400.0;
        let (mut asked, mut answered) = (0u64, 0u64);
        let (mut open, mut ignored) = (0u64, 0u64);
        let told: Vec<Value> = st.fates.iter().filter(|(seat, _)| !self.cannot_answer(seat, now))
            .map(|(seat, row)| {
                let fate = row.fate;
                (asked, answered, open, ignored) =
                    (asked + fate.asked as u64, answered + fate.answered as u64, open + fate.open as u64, ignored + fate.ignored as u64);
                json!({"seat": seat, "asked": fate.asked, "answered": fate.answered, "open": fate.open,
                       "ignored": fate.ignored, "asks": row.told})
            }).collect();
        let (mut asked_in_window, mut answered_in_window) = (0u64, 0u64);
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
            (asked_in_window, answered_in_window) = (asked_in_window + a, answered_in_window + n);
            let record = crate::record::record_read(&self.state_root, seat).ok().flatten();
            let entry = programs.entry(program_of(record.as_ref())).or_default();
            *entry = (entry.0 + a, entry.1 + n);
        }
        let known: Vec<String> = KNOWN_PAINS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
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
        let rows = (!st.low_ratings.is_empty()).then(|| self.rows().ok()).flatten();
        let (mut unhelped, mut named_not_helped, mut longest_without_help_s) = (0u64, 0u64, None::<u64>);
        let unhappy: Vec<Value> = st.low_ratings.iter().map(|l| {
            let lead = self.seat_owner(&l.seat, now).ok();
            let helper = keeper.clone().filter(|k| !k.eq_ignore_ascii_case(&l.seat)).or_else(|| lead.clone());
            let owned = rows.as_ref().and_then(|r| self.owned_mood(r, &l.seat, l.blocker.as_deref(), &l.pains));
            if owned.is_none() {
                if helper.is_some() {
                    named_not_helped += 1;
                }
                unhelped += 1;
                let dur = (now - l.at).max(0.0) as u64;
                longest_without_help_s = Some(longest_without_help_s.map_or(dur, |prev| prev.max(dur)));
            }
            let lead_told_at = (now - l.at >= HELPER_WAIT_S as f64 && owned.is_none())
                .then(|| (l.at + HELPER_WAIT_S as f64).round());
            json!({"seat": l.seat, "rating": l.rating, "reason": l.blocker.clone().or_else(|| l.why.clone()),
                   "since": l.at.round(), "helper": helper, "row": owned.as_ref().map(|(id, _)| id.as_str()),
                   "lead_told_at": lead_told_at})
        }).collect();
        let unhappy_now = unhappy.len() as u64;
        let mut told = told;
        told.sort_by(|a, b| b["ignored"].as_u64().unwrap_or(0).cmp(&a["ignored"].as_u64().unwrap_or(0))
            .then_with(|| b["open"].as_u64().unwrap_or(0).cmp(&a["open"].as_u64().unwrap_or(0)))
            .then_with(|| a["seat"].as_str().unwrap_or("").cmp(b["seat"].as_str().unwrap_or(""))));
        told.truncate(TOLD_SHOWN);
        json!({"at": now.round(), "window_s": WINDOW_S, "asked": asked, "answered": answered, "open": open, "ignored": ignored,
               "window_asked": asked_in_window, "window_answered": answered_in_window, "told": told, "rated": rated, "fives": fives,
               "fives_share": (rated > 0).then(|| (fives as f64 / rated as f64 * 100.0).round() / 100.0),
               "unhappy_now": unhappy_now,
               "unhappy_without_help": unhelped,
               "named_not_helped": named_not_helped,
               "longest_unhappy_without_help_s": longest_without_help_s,
               "unhappy": unhappy,
               "missing": missing.into_iter().take(5).map(|(cause, count)| json!({"cause": cause, "count": count})).collect::<Vec<_>>(),
               "programs": programs.into_iter().map(|(program, (a, n))| json!({"program": program, "asked": a, "answered": n})).collect::<Vec<_>>()})
    }
}

/// [`Shared::number`] as `fleet q mood` prints it.
fn number_lines(v: &Value, now: f64) -> Vec<String> {
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    let (rated, fives) = (n("rated"), n("fives"));
    let pct = if rated > 0 { format!(" ({}%)", ((fives as f64 / rated as f64) * 100.0).round() as u64) } else { String::new() };
    let unhappy_n = v["unhappy_now"].as_u64().unwrap_or_else(|| v["unhappy"].as_array().map_or(0, Vec::len) as u64);
    let sad = if unhappy_n == 0 {
        "0 unhappy now".to_owned()
    } else if let Some(s) = v["longest_unhappy_without_help_s"].as_u64() {
        format!("{unhappy_n} unhappy now (longest without help {})", ago(s as f64))
    } else {
        format!("{unhappy_n} unhappy now (all helped)")
    };
    let mut out = vec![format!("  asked {}, answered {}, open {} (owed, no turn since), ignored {}; in the last 24 h: asked {}, answered {}; {fives} of {rated} ratings were a 5{pct}; {sad}",
                               n("asked"), n("answered"), n("open"), n("ignored"), n("window_asked"), n("window_answered"))];
    let ignored = v["told"].as_array().into_iter().flatten()
        .filter(|t| t["ignored"].as_u64().unwrap_or(0) > 0)
        .map(|t| {
            let asks = t["asks"].as_array().into_iter().flatten()
                .filter(|a| a["why"].as_str() == Some("ignored"))
                .map(|a| ago(now - a["at"].as_f64().unwrap_or(now))).collect::<Vec<_>>();
            format!("@{} ({} ignored, {} owed{})", t["seat"].as_str().unwrap_or("?"), t["ignored"].as_u64().unwrap_or(0),
                    t["open"].as_u64().unwrap_or(0),
                    if asks.is_empty() { String::new() } else { format!(", the asks {} ago", asks.join(", ")) })
        }).collect::<Vec<_>>();
    if !ignored.is_empty() {
        out.push(format!("  asks ignored: {}", ignored.join(", ")));
    }
    for u in v["unhappy"].as_array().into_iter().flatten() {
        out.push(format!("  unhappy: @{} ({}/5) for {}, helped by @{}: {}", u["seat"].as_str().unwrap_or("?"), u["rating"],
                         ago(now - u["since"].as_f64().unwrap_or(now)), u["helper"].as_str().unwrap_or("nobody"),
                         u["reason"].as_str().unwrap_or("no reason")));
    }
    let missing = v["missing"].as_array().into_iter().flatten()
        .map(|m| format!("{} ({})", m["cause"].as_str().unwrap_or("?"), m["count"])).collect::<Vec<_>>();
    let named_n = v["named_not_helped"].as_u64().unwrap_or(0);
    if named_n > 0 {
        out.push(format!("  named, not yet helped ({named_n}): a helper is named for {named_n} agent(s) and no row owns it yet"));
    }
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
    match tell(lead, &format!("[FYI] @{lead} {} {waited}: {}", b.id, b.why), &format!("mood/breach/{}", b.id)) {
        Ok(()) => Answer::Done(format!("posted {lead}")),
        Err(e) => Answer::Done(format!("post undelivered: {e}")),
    }
}

/// Mount `fleet q mood`, the `mood-obligations` subscription and the `mood-wake` remedy over `global`.
pub fn mount_with_doors(bones: &Bones, global: &Path, state_root: &Path, chat_dir: Option<&Path>, seams: Seams, doors: MoodDoors) -> Result<(), String> {
    let shared = Arc::new(Shared::new(global, state_root, chat_dir, seams, doors));
    let mood_shared = Arc::clone(&shared);
    bones.bind_pulse_mood(Arc::new(move |seat, now| phrase(&mood_shared, seat, now)));
    let tell = shared.seams.tell.clone();
    let helped = Arc::clone(&shared);
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| {
        // A low rating a row already answers is being helped: the lead is not told.
        let seat = b.id.starts_with(PREFIX_LOW).then(|| b.args.get("seat").and_then(Value::as_str)).flatten();
        let pains: Vec<String> = b.args.get("pains").and_then(Value::as_array)
            .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        match seat.and_then(|seat| helped.rows().ok().and_then(|r| helped.owned_mood(&r, seat, None, &pains))) {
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
                                     body: Box::new(Projection { shared, last: None, folded: None }) })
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
const ROW_WORDS: &str = "row:";
/// What joins the row and the seat in a [`ROW_WORDS`] key.
const ROW_WORDS_SEP: char = '/';
const RING_HOURLY_S: f64 = 3600.0;
const RING_KEY: &str = "ring:";
const COMMENT_KEY: &str = "comment:";
const ASK_SENT: &str = "ask:";

fn cause_key_for(seat: &str, pains: &[String]) -> String {
    pains.first().map_or_else(|| format!("seat:{}", seat.to_lowercase()), |p| format!("pain:{p}"))
}

fn kept_words<'a>(kept: &'a Map<String, Value>, seat: &str, id: &str) -> Option<&'a str> {
    kept.get(&format!("{ROW_WORDS}{id}{ROW_WORDS_SEP}{seat}"))
        .or_else(|| kept.get(seat).filter(|r| r["row"] == id))
        .or_else(|| kept.get(&format!("{ROW_WORDS}{id}")))
        .and_then(|r| r["words"].as_str())
}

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
    let retain_days: i64 = 29;
    let excluded = vec!["ax-sandbox-".to_owned()];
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
        Arc::new(Shared::new(global, global, None, Seams { setting, relaunch: None, tell: Some(tell), rows, lands: None, stood_down: None }, MoodDoors::default()))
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

    /// danger: release: failed task-union, git, or release-dir reads must surface as Failed/unread, never Unchanged or clean empty
    #[test]
    fn sub_key_and_fire_cache_cured_and_owned_scans_and_invalidate_on_union_or_release_change() {
        let (root, global) = workdir("cache");
        let estate = root.join("estate");
        // Three commits in line: what was live before, the cure, the release after it.
        let repo = root.join("repo").to_string_lossy().into_owned();
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let all = [&["-c", "user.name=a", "-c", "user.email=a@example.com"], args].concat();
            crate::experts::git(&repo, &all).filter(|ran| ran.ok()).unwrap_or_else(|| panic!("git {args:?}")).out_text().trim().to_owned()
        };
        git(&["init", "-q"]);
        let [sha0, sha1, sha2] = ["before", "cure", "after"].map(|word| {
            git(&["commit", "-q", "--allow-empty", "-m", word]);
            git(&["rev-parse", "HEAD"])
        });
        let (sha0, sha1, sha2) = (sha0.as_str(), sha1.as_str(), sha2.as_str());
        std::fs::create_dir_all(global.join(".state/seat-mood")).unwrap();
        for sha in [sha0, sha1, sha2] {
            std::fs::create_dir_all(estate.join("releases").join(sha)).unwrap();
        }
        let live_link = estate.join("live");
        std::os::unix::fs::symlink(estate.join("releases").join(sha1), &live_link).unwrap();

        let rel_at = std::fs::symlink_metadata(&live_link)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        for (sha, ago) in [(sha0, 1000.0), (sha1, 5.0), (sha2, 4.0)] {
            let at = std::time::UNIX_EPOCH + Duration::from_secs_f64(rel_at - ago);
            std::fs::File::open(estate.join("releases").join(sha)).unwrap().set_modified(at).unwrap();
        }
        let named = rel_at - 10.0;
        let closed_by = {
            let repo = repo.clone();
            move |why: &str, sha: Option<&str>| {
                let mut row = make_row("done", "Fix — PAIN:Slow-Land regression", Some("lead-1"), None);
                let m = Arc::make_mut(&mut row);
                m.insert("closed".into(), json!({"at": rel_at - 60.0, "why": why, "by": "lead-1"}));
                if let Some(sha) = sha {
                    m.insert("closed_commit".into(), json!({"repo": repo, "sha": sha}));
                }
                row
            }
        };

        // Include non-ASCII titles (em-dash) to verify exact non-ASCII title matching parity.
        let mut map = BTreeMap::new();
        map.insert("task/1".to_owned(), closed_by("cured", Some(sha1)));
        map.insert(
            "task/2".to_owned(),
            make_row("open", "Investigate — slow-landing latency", Some("lead-1"), None),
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
        st.pain_seats.insert("slow-land".to_owned(), vec!["seat-alpha".to_owned(), "seat-beta".to_owned(), "seat-gamma".to_owned()]);
        st.pain_named.insert(("slow-land".to_owned(), "seat-alpha".to_owned()), named);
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
        let out = sub_runner.run_at(rel_at + 10.0, fleetd_infra::time::safe_system_time((rel_at + 10.0).max(0.0)));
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
        let _f2 = sub_runner.fire(&st, rel_at + 20.0, fleetd_infra::time::safe_system_time((rel_at + 20.0).max(0.0)));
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
        let _f3 = sub_runner.fire(&st, rel_at + 30.0, fleetd_infra::time::safe_system_time((rel_at + 30.0).max(0.0)));
        let cure_tells = told.lock().unwrap().iter().filter(|(_, _, k)| k.starts_with("mood-cure/")).count();
        assert_eq!(cure_tells, 1, "one cure is asked about once, not once per release");

        // What is no cure: a duplicate close, one whose target is still open, an open sibling, a cure live before the naming.
        let asks = |rows: Vec<(&str, Arc<Map<String, Value>>)>, st: &MoodState| {
            let union: Union = Arc::new(rows.into_iter().map(|(id, r)| (id.to_owned(), r)).collect());
            shared.cure_asks(st, &union, sha2, rel_at + 1.0).0.len()
        };
        let open = |title: &str| make_row("open", title, Some("lead-1"), None);
        let cure = || closed_by("cured", Some(sha1));
        let duplicate = || closed_by("duplicate-of task/9", None);
        assert_eq!(asks(vec![("task/1", cure())], &st), 1, "control: a commit close that came live since the naming");
        assert_eq!(asks(vec![("task/4", duplicate())], &st), 0, "a duplicate close is no cure");
        assert_eq!(asks(vec![("task/1", cure()), ("task/4", duplicate()), ("task/9", open("one shared store"))], &st), 0,
                   "the row a duplicate was folded into is open");
        assert_eq!(asks(vec![("task/1", cure()), ("task/5", open("slow-land again"))], &st), 0, "an open sibling");
        assert_eq!(asks(vec![("task/1", closed_by("cured", Some(sha0)))], &st), 0, "a cure that was live when the seat named it");

        let other_repo = root.join("other-project").to_string_lossy().into_owned();
        let non_git = root.join("not-a-git-repo").to_string_lossy().into_owned();
        let deleted = root.join("deleted-worktree").to_string_lossy().into_owned();
        std::fs::create_dir_all(&other_repo).unwrap();
        std::fs::create_dir_all(&non_git).unwrap();
        let ogit = |args: &[&str]| {
            let all = [&["-c", "user.name=a", "-c", "user.email=a@example.com"], args].concat();
            crate::experts::git(&other_repo, &all).filter(|r| r.ok()).unwrap().out_text().trim().to_owned()
        };
        ogit(&["init", "-q"]);
        ogit(&["commit", "-q", "--allow-empty", "-m", "other"]);
        let other_sha = ogit(&["rev-parse", "HEAD"]);
        let closed_in = |r: &str, sha: &str| {
            let mut row = closed_by("cured", Some(sha));
            Arc::make_mut(&mut row).insert("closed_commit".into(), json!({"repo": r, "sha": sha}));
            row
        };
        for (tag, r, sha, expect_unread) in [
            ("other-project", other_repo.as_str(), other_sha.as_str(), false),
            ("deleted-dir", deleted.as_str(), sha1, true),
            ("non-git-dir", non_git.as_str(), sha1, true),
        ] {
            let u: Union = Arc::new(BTreeMap::from([("task/1".to_owned(), closed_in(r, sha))]));
            let (a, un) = shared.cure_asks(&st, &u, sha2, rel_at + 1.0);
            assert!(a.is_empty() && un.is_empty() != expect_unread, "{tag}: asks={a:?} unread={un:?}");
        }

        // (a) run_at must bypass last_key Unchanged on rows Err or cure_asks unread when cured == [].
        let mut st_pain = MoodState::default();
        st_pain.pain_seats.insert("slow-land".to_owned(), vec!["seat-alpha".to_owned()]);
        st_pain.pain_named.insert(("slow-land".to_owned(), "seat-alpha".to_owned()), named);
        let empty_u: Union = Arc::new(BTreeMap::new());
        let del_u: Union = Arc::new(BTreeMap::from([("task/1".to_owned(), closed_in(&deleted, sha1))]));
        let rows_res: Arc<Mutex<Result<Union, String>>> = Arc::new(Mutex::new(Ok(Arc::clone(&empty_u))));
        let rr = Arc::clone(&rows_res);
        let estate_s2 = estate.to_string_lossy().into_owned();
        let s2: Setting = Arc::new(move |k: &str| match k {
            "alive.mood" => json!(true),
            "mood.lead_seat" => json!("lead-1"),
            "mood.obligation_seats" => json!(3),
            k if k == crate::seathooks::ESTATE_ROOT_KEY => json!(estate_s2),
            _ => Value::Null,
        });
        let shared2 = test_shared(&global, s2, recorder().1, Some(Arc::new(move || rr.lock().unwrap().clone())));
        *hold(&shared2.state) = st_pain.clone();
        let mut sub2 = Sub { shared: Arc::clone(&shared2), opener: bones.opener(), last_key: None };
        for (fault, needle) in [(Err("task union unavailable".to_owned()), "task union unavailable"), (Ok(del_u), "did not read")] {
            *rows_res.lock().unwrap() = Ok(Arc::clone(&empty_u));
            assert!(matches!(sub2.run_at(rel_at + 40.0, fleetd_infra::time::safe_system_time((rel_at + 40.0).max(0.0))), Outcome::Changed));
            assert!(matches!(sub2.run_at(rel_at + 41.0, fleetd_infra::time::safe_system_time((rel_at + 41.0).max(0.0))), Outcome::Unchanged));
            *rows_res.lock().unwrap() = fault;
            let out = sub2.run_at(rel_at + 42.0, fleetd_infra::time::safe_system_time((rel_at + 42.0).max(0.0)));
            assert!(matches!(out, Outcome::Failed(ref m) if m.contains(needle)), "{needle}: {out:?}");
            assert!(sub2.last_key.is_none());
        }

        // (c) kept_releases: ENOTDIR surfaces as Err/unread; NotFound and unset estate_root stay clean.
        let bad_estate = root.join("estate-file");
        std::fs::create_dir_all(&bad_estate).unwrap();
        std::fs::write(bad_estate.join("releases"), b"file").unwrap();
        let estate_setting = |p: Option<PathBuf>| -> Setting {
            Arc::new(move |k: &str| match (k, &p) {
                (k, Some(path)) if k == crate::seathooks::ESTATE_ROOT_KEY => json!(path.to_string_lossy()),
                _ => Value::Null,
            })
        };
        let (s_bad, s_miss, s_unset) = (estate_setting(Some(bad_estate)), estate_setting(Some(root.join("no-estate"))), estate_setting(None));
        assert!(kept_releases(&global, &s_bad).is_err(), "ENOTDIR read_dir must Err");
        assert!(kept_releases(&global, &s_miss).unwrap().is_empty(), "NotFound releases/ stays clean");
        let unset_global = root.join("unset-global");
        std::fs::create_dir_all(&unset_global).unwrap();
        std::fs::write(unset_global.join("settings.json"), b"{").unwrap();
        assert!(estate_root(&unset_global, &s_unset).is_none() && kept_releases(&unset_global, &s_unset).unwrap().is_empty());
        let u_cure: Union = Arc::new(BTreeMap::from([("task/1".to_owned(), cure())]));
        assert!(!test_shared(&global, s_bad, recorder().1, None).cure_asks(&st_pain, &u_cure, sha2, rel_at + 1.0).1.is_empty());
        assert!(test_shared(&global, s_miss, recorder().1, None).cure_asks(&st_pain, &u_cure, sha2, rel_at + 1.0).1.is_empty());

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

        // An agent on another computer: its record and its own check-in, no meter.
        std::fs::write(seats.join("far-agent.json"), json!({"name": "far-agent"}).to_string()).unwrap();
        std::fs::create_dir_all(global.join("remote-seat/gates")).unwrap();
        std::fs::write(global.join("remote-seat/gates/far-agent.json"), "{}").unwrap();
        std::fs::write(mdir.join("far-agent.json"), json!({"word": "content", "at": now - 30.0}).to_string()).unwrap();

        let setting: Setting = Arc::new(|k: &str| match k {
            "seats.guest_sessions" => json!(["far-agent=1"]),
            _ => Value::Null,
        });
        let st = refresh(&global, &setting, now);
        let live: Vec<&str> = st.live.iter().map(|r| r.seat.as_str()).collect();
        assert_eq!(live, ["real-agent", "far-agent"], "a name with no seat record is no agent, and a TEST seat is none: {live:?}");
        let said = lines(&st, now).join("\n");
        assert!(said.contains("not measured (another computer)"), "{said}");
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
        assert!(sub.fire(&spell(c1, 3), now, fleetd_infra::time::safe_system_time((now).max(0.0))).is_empty(), "spell one fires clean");
        assert!(sub.fire(&spell(c2, 2), now, fleetd_infra::time::safe_system_time((now).max(0.0))).is_empty(), "spell two fires clean");

        let keys: Vec<String> = told.lock().unwrap().iter().map(|t| t.2.clone()).collect();
        let (k1, k2) = (format!("mood/ask/a1/{}", occasion_ms(c1)), format!("mood/ask/a1/{}", occasion_ms(c2)));
        assert!(keys.contains(&k1) && keys.contains(&k2), "each spell's tell names its occasion: {keys:?}");
        assert!(bones.held(&format!("mood-ask/a1/{}", occasion_ms(c1))).is_some(), "spell one's obligation stands");
        assert!(bones.held(&format!("mood-ask/a1/{}", occasion_ms(c2))).is_some(), "spell two's obligation stands");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: revert: `moodsub::Shared::said_itself` previously called uncached `read_no_follow(..., 1 MiB, true)`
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
            Seams { setting, relaunch: None, tell: None, rows: None, lands: None, stood_down: None },
            MoodDoors::default(),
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
            std::fs::write(mdir.join(format!("{seat}.measured")), json!({"state": "walled", "at": now - 60.0}).to_string()).unwrap();
            std::fs::write(mdir.join(format!("{seat}.asked")), json!({"at": now - 10.0, "asks": [now - 100.0, now - 10.0]}).to_string()).unwrap();
        }
        let setting: Setting = Arc::new(|_k: &str| Value::Null);
        let shared = Shared::new(&root, &root, None, Seams { setting, relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default());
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


    /// danger: reached-people: an agent woken in its sleep is not there to answer, so its asks are owed, never ignoring.
    #[test]
    fn an_ask_before_the_seats_wake_is_owed_not_ignored() {
        let now = 1_798_650_000.0;
        let root = std::env::temp_dir().join(format!("moodsub-wake-15813-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mdir = root.join(".state/seat-mood");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(root.join("seats/asleep-seat.json"),
                       json!({"seat": "asleep-seat", "title": "worker", "started_at": now - 3600.0}).to_string()).unwrap();
        // Asked 5 h ago, while the seat was asleep: it woke an hour ago and has taken a turn since.
        std::fs::write(mdir.join("asleep-seat.asked"),
                       json!({"seat": "asleep-seat", "at": now - 18_000.0, "asks": [now - 18_000.0]}).to_string()).unwrap();
        std::fs::write(mdir.join("asleep-seat.measured"),
                       json!({"state": "flowing", "score": 0, "cause": "none", "seat": "asleep-seat", "at": now - 600.0}).to_string()).unwrap();

        let setting: Setting = Arc::new(|_k: &str| Value::Null);
        let shared = Shared::new(&root, &root, None, Seams { setting, relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default());
        let st = shared.refresh(now);
        let fate = st.fates["asleep-seat"].fate;
        assert_eq!((fate.asked, fate.answered, fate.ignored, fate.open), (1, 0, 0, 1),
                   "an ask at or before the seat's last wake fell into a sleep it was not there to answer");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: an agent asked and never answered stands unseen when the number leaves a gap.
    #[test]
    fn the_mood_number_tells_an_ignored_ask_from_one_still_open() {
        let now = 1_798_650_000.0;
        let root = std::env::temp_dir().join(format!("moodsub-told-17683-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mdir = root.join(".state/seat-mood");
        std::fs::create_dir_all(&mdir).unwrap();
        let rest_dir = root.join(".state/seat-rest");
        std::fs::create_dir_all(&rest_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        for seat in ["told-answered", "told-open", "told-ignored", "told-resting"] {
            std::fs::write(root.join(format!("seats/{seat}.json")), json!({"seat": seat, "title": "worker"}).to_string()).unwrap();
        }
        let marks = |seat: &str, asks: &[f64]| {
            std::fs::write(mdir.join(format!("{seat}.asked")),
                          json!({"seat": seat, "at": asks.last().copied().unwrap_or(now), "asks": asks}).to_string()).unwrap();
        };
        // A rest that still stands: the seat is not there to answer, so its silence is no ignoring.
        let resting = |seat: &str, at: f64| {
            std::fs::write(rest_dir.join(format!("{seat}.json")),
                           json!({"v": 1, "seat": seat, "by": "owner", "because": "away", "at": at, "until": Value::Null}).to_string()).unwrap();
        };
        // Four agents, one of each kind: answered, owed, ignored, and resting.
        marks("told-answered", &[now - 7200.0, now - 3600.0]);
        marks("told-open", &[now - 36_000.0, now - 7200.0]);
        marks("told-ignored", &[now - 90_000.0, now - 7200.0]);
        marks("told-resting", &[now - 90_000.0, now - 7200.0]);
        resting("told-resting", now - 86_400.0);
        // The ledger holds the answer with its time: an answer row is what makes an ask answered.
        let answers = [
            // Both asks answered: 30 minutes after the first, an hour after the second.
            ("told-answered", now - 5400.0),
            ("told-answered", now - 1800.0),
            // Asked 10 h ago and answered 9 h ago; asked again 2 h ago with no answer, so that ask is owed.
            ("told-open", now - 32_400.0),
        ];
        std::fs::write(root.join(".state/seat-mood.jsonl"),
                       answers.iter().map(|(seat, at)| format!("{}\n", json!({"seat": seat, "word": "steady", "at": at})))
                           .collect::<String>()).unwrap();

        let setting: Setting = Arc::new(|_k: &str| Value::Null);
        let shared = Shared::new(&root, &root, None, Seams { setting, relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default());
        let st = shared.refresh(now);
        let number = shared.number(&st, now);
        let told = |seat: &str| number["told"].as_array().into_iter().flatten()
            .find(|t| t["seat"].as_str() == Some(seat)).cloned().unwrap_or(Value::Null);
        assert_eq!(told("told-answered")["asked"], json!(2));
        assert_eq!(told("told-answered")["answered"], json!(2), "a check-in of its own after the ask answers it");
        assert_eq!(told("told-answered")["open"], json!(0));
        assert_eq!(told("told-open")["open"], json!(1), "asked 2 h ago with no answer: the ask is still owed");
        assert_eq!(told("told-open")["ignored"], json!(0));
        assert_eq!(told("told-ignored")["ignored"], json!(1),
                   "25 h old with no answer: ignored, and named, while the 2 h ask of the same seat is still owed");
        assert_eq!(told("told-ignored")["open"], json!(1));
        let why = |seat: &str| st.fates[seat].told.iter()
            .map(|a| (a["at"].as_f64().unwrap_or(0.0) as u64, a["why"].as_str().unwrap_or("?").to_owned())).collect::<Vec<(u64, String)>>();
        assert_eq!(why("told-ignored"),
                   vec![(now as u64 - 90_000, "ignored".to_owned()), (now as u64 - 7200, "open".to_owned())],
                   "every ask is shown with what became of it: {:?}", why("told-ignored"));
        assert!(!st.fates.contains_key("told-resting"),
                "a seat at rest is not there to answer, so it is never counted as ignoring: {:?}", st.fates.keys());
        assert!(number["told"].as_array().is_none_or(|t| !t.iter().any(|row| row["seat"].as_str() == Some("told-resting"))),
                "a seat at rest leaves the number, as before: {number}");
        assert_eq!(number["asked"], json!(6), "every ask the ledger holds, not only the last 24 h");
        assert_eq!(number["answered"], json!(3));
        assert_eq!(number["open"], json!(2));
        assert_eq!(number["ignored"], json!(1));
        assert_eq!(number["window_asked"], json!(5), "the two the number knew, over the last 24 h alone (the ask 25 h old is out of it)");
        assert_eq!(number["window_answered"], json!(3));
        assert_eq!(number["asked"], number["answered"].as_u64().unwrap() + number["open"].as_u64().unwrap() + number["ignored"].as_u64().unwrap(),
                   "asked is answered plus open plus ignored, so the number cannot leave a gap");
        let said = number_lines(&number, now).join("\n");
        assert!(said.contains("ignored 1"), "{said}");
        assert!(said.contains("@told-ignored"), "the agents whose asks were ignored are named: {said}");
        assert!(said.contains("1d"), "the age of the ignored ask is said: {said}");
        assert!(!said.contains("@told-open"), "an ask still owed is not named as ignored: {said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn program_of_identifies_vendor_cli_models_without_cli_field() {
        let rec = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(program_of(Some(&rec(json!({"harness": "vendor-cli", "model": "gemini-4-neon-high"})))), "gemini");
        assert_eq!(program_of(Some(&rec(json!({"harness": "vendor-cli", "model": "grok-4.7-xhigh"})))), "grok");
        assert_eq!(program_of(Some(&rec(json!({"harness": "vendor-cli", "cli": "devin", "model": "devin/swe-2-flash"})))), "devin");
        assert_eq!(program_of(Some(&rec(json!({"harness": "claude-native", "model": "claude-opus-5-6[1m]"})))), "claude");
        assert_eq!(program_of(Some(&rec(json!({"harness": "claude-proxy", "provider": "local"})))), "qwen4");
    }

    #[test]
    fn post_sends_fyi_not_act() {
        use std::sync::Mutex;
        let told = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let t_ref = Arc::clone(&told);
        let tell: fleetd_bones::bnw::Tell = Arc::new(move |to: &str, body: &str, key: &str| {
            t_ref.lock().unwrap().push((to.to_owned(), body.to_owned(), key.to_owned()));
            Ok(())
        });
        let b = Breach {
            id: "mood-low/seat-a",
            owner: "seat-a",
            args: &json!({"seat": "seat-a", "lead": "lead-1"}),
            why: "@seat-a rated 1/5",
        };
        let answer = post(Some(&tell), &b);
        assert!(matches!(answer, Answer::Done(_)), "post returns Done");
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1, "tell was called once");
        let (to, body, key) = &told[0];
        assert_eq!(to, "lead-1", "told the lead");
        assert!(body.starts_with("[FYI]"), "body starts with [FYI], not [ACT]: {body}");
        assert!(!body.starts_with("[ACT]"), "body does not start with [ACT]");
        assert_eq!(key, "mood/breach/mood-low/seat-a", "key names the breach");
    }

    #[test]
    fn checkin_staleness_follows_ask_every_s_plus_one_hour_while_measured_liveness_stays_12h() {
        let (root, global) = workdir("stale-4h-15022");
        let mdir = global.join(".state/seat-mood");
        let seats = global.join("seats");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::create_dir_all(&seats).unwrap();
        let now = 1_800_000_000.0_f64;

        // 1. Live (.measured 8h old <= 12h), check-in 5h old (> 4h default -> STALE), 2 unanswered asks since check-in.
        std::fs::write(seats.join("s-stale-5h.json"), json!({"seat": "s-stale-5h"}).to_string()).unwrap();
        std::fs::write(mdir.join(format!("s-stale-5h{MEASURED}")), json!({"state": "flowing", "at": now - 8.0 * 3600.0}).to_string()).unwrap();
        std::fs::write(mdir.join("s-stale-5h.json"), json!({"word": "focused", "rating": 4, "at": now - 5.0 * 3600.0}).to_string()).unwrap();
        std::fs::write(mdir.join("s-stale-5h.asked"), json!({"at": now - 1800.0, "asks": [now - 4.0 * 3600.0, now - 1800.0]}).to_string()).unwrap();

        // 2. Live (.measured 8h old <= 12h), check-in 3h old (<= 4h -> fresh), 2 asks since check-in.
        std::fs::write(seats.join("s-fresh-3h.json"), json!({"seat": "s-fresh-3h"}).to_string()).unwrap();
        std::fs::write(mdir.join(format!("s-fresh-3h{MEASURED}")), json!({"state": "flowing", "at": now - 8.0 * 3600.0}).to_string()).unwrap();
        std::fs::write(mdir.join("s-fresh-3h.json"), json!({"word": "focused", "rating": 4, "at": now - 3.0 * 3600.0}).to_string()).unwrap();
        std::fs::write(mdir.join("s-fresh-3h.asked"), json!({"at": now - 1800.0, "asks": [now - 2.0 * 3600.0, now - 1800.0]}).to_string()).unwrap();

        // 3. Dead (.measured 13h old > 12h), check-in 5h old -> excluded from live and ask_stale.
        std::fs::write(seats.join("s-dead-13h.json"), json!({"seat": "s-dead-13h"}).to_string()).unwrap();
        std::fs::write(mdir.join(format!("s-dead-13h{MEASURED}")), json!({"state": "flowing", "at": now - 13.0 * 3600.0}).to_string()).unwrap();
        std::fs::write(mdir.join("s-dead-13h.json"), json!({"word": "focused", "rating": 4, "at": now - 5.0 * 3600.0}).to_string()).unwrap();
        std::fs::write(mdir.join("s-dead-13h.asked"), json!({"at": now - 1800.0, "asks": [now - 4.0 * 3600.0, now - 1800.0]}).to_string()).unwrap();

        // Default (unset -> 10800s -> stale_s = 14400s = 4h).
        let s_def: Setting = Arc::new(|_| Value::Null);
        let shared_def = Shared::new(&global, &global, None, Seams { setting: Arc::clone(&s_def), relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default());
        let st = shared_def.refresh(now);
        assert_eq!(st.stale_s, 14_400.0, "default stale_s must be 4h (10800 + 3600)");
        let live_names: Vec<&str> = st.live.iter().map(|r| r.seat.as_str()).collect();
        assert!(live_names.contains(&"s-stale-5h") && live_names.contains(&"s-fresh-3h"), "8h measured seats must stay live: {live_names:?}");
        assert!(!live_names.contains(&"s-dead-13h"), "13h measured seat must not be live: {live_names:?}");
        assert!(st.live.iter().find(|r| r.seat == "s-stale-5h").unwrap().stale, "5h check-in must be stale under 4h window");
        assert!(!st.live.iter().find(|r| r.seat == "s-fresh-3h").unwrap().stale, "3h check-in must stay fresh under 4h window");
        let ask_stale: Vec<&str> = st.ask_stale.iter().map(|a| a.seat.as_str()).collect();
        assert_eq!(ask_stale, ["s-stale-5h"], "only 5h-stale live seat is ask_stale: {ask_stale:?}");
        assert!(shared_def.seat_is_ask_stale("s-stale-5h", now), "seat_is_ask_stale must agree for 5h stale");
        assert!(!shared_def.seat_is_ask_stale("s-fresh-3h", now), "seat_is_ask_stale must agree for 3h fresh");
        assert!(!shared_def.seat_is_ask_stale("s-dead-13h", now), "seat_is_ask_stale must stay false past 12h measured");
        let rendered = lines(&st, now).join("\n");
        assert!(rendered.contains("older than 4h"), "fleet q mood must display 4h stale window:\n{rendered}");

        // Custom mood.ask_every_s = 7200 (2h) -> stale_s = 10800s (3h): 3h check-in is fresh, 5h stale; override 3600 -> 2h makes 3h stale.
        let s_2h: Setting = Arc::new(|k| if k == "mood.ask_every_s" { json!(3600) } else { Value::Null });
        let st_2h = Shared::new(&global, &global, None, Seams { setting: s_2h, relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default()).refresh(now);
        assert_eq!(st_2h.stale_s, 7_200.0, "3600 + 3600 = 2h");
        assert!(st_2h.live.iter().find(|r| r.seat == "s-fresh-3h").unwrap().stale, "3h check-in is stale under 2h window");

        // mood.ask_every_s = 0 -> falls back to 12h (43200s): 5h check-in is NOT stale.
        let s_off: Setting = Arc::new(|k| if k == "mood.ask_every_s" { json!(0) } else { Value::Null });
        let st_off = Shared::new(&global, &global, None, Seams { setting: s_off, relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default()).refresh(now);
        assert_eq!(st_off.stale_s, 43_200.0, "mood.ask_every_s=0 falls back to 12h");
        assert!(!st_off.live.iter().find(|r| r.seat == "s-stale-5h").unwrap().stale, "5h check-in is fresh under 12h fallback");

        // Shipped catalog default must be 10800s (3h) so <4h does not revert when host overrides expire.
        assert_eq!(fleetd_infra::settings_read::fleet_default_i64("mood.ask_every_s"), 10_800, "shipped mood.ask_every_s default must be 10800");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resting_seats_leave_live_stale_list_and_expired_rest_returns() {
        let (root, global) = workdir("resting-live-15022");
        let mdir = global.join(".state/seat-mood");
        let rdir = global.join(".state/seat-rest");
        let seats = global.join("seats");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::create_dir_all(&seats).unwrap();
        let now = 1_800_000_000.0_f64;

        for name in ["awake-stale", "wall-rest", "nothing-left-rest", "ended-rest"] {
            std::fs::write(seats.join(format!("{name}.json")), json!({"seat": name}).to_string()).unwrap();
            std::fs::write(mdir.join(format!("{name}{MEASURED}")), json!({"state": "flowing", "at": now - 600.0}).to_string()).unwrap();
            std::fs::write(mdir.join(format!("{name}.json")), json!({"word": "steady", "rating": 4, "at": now - 6.0 * 3600.0}).to_string()).unwrap();
        }
        // Active wall rest (future `until`).
        std::fs::write(rdir.join("wall-rest.json"), json!({
            "v": 1, "seat": "wall-rest", "by": "seat-health wall door", "role": "derived",
            "because": "out of credit", "at": now - 1800.0, "until": now + 36_000.0, "ended": null
        }).to_string()).unwrap();
        // Active nothing-left rest (`until: null`, `answers_only: true`).
        std::fs::write(rdir.join("nothing-left-rest.json"), json!({
            "v": 1, "seat": "nothing-left-rest", "by": "nothing-left", "role": "derived",
            "because": "nothing left", "answers_only": true, "at": now - 3600.0, "until": null, "ended": null
        }).to_string()).unwrap();
        // Ended rest (back awake).
        std::fs::write(rdir.join("ended-rest.json"), json!({
            "v": 1, "seat": "ended-rest", "by": "nothing-left", "role": "derived",
            "because": "nothing left", "at": now - 7200.0, "until": null,
            "ended": {"at": now - 1200.0, "by": "nothing-left", "role": "derived", "because": "given a turn"}
        }).to_string()).unwrap();

        let setting: Setting = Arc::new(|_| Value::Null);
        let st = Shared::new(&global, &global, None, Seams { setting, relaunch: None, tell: None, rows: None, lands: None, stood_down: None }, MoodDoors::default()).refresh(now);
        let live_names: Vec<&str> = st.live.iter().map(|r| r.seat.as_str()).collect();
        assert!(live_names.contains(&"awake-stale"), "awake seat must stay in st.live: {live_names:?}");
        assert!(live_names.contains(&"ended-rest"), "ended rest must return to st.live: {live_names:?}");
        assert!(!live_names.contains(&"wall-rest"), "wall-rested seat must leave st.live: {live_names:?}");
        assert!(!live_names.contains(&"nothing-left-rest"), "nothing-left rested seat must leave st.live: {live_names:?}");
        let rendered = lines(&st, now).join("\n");
        assert!(rendered.contains("check-ins: 2 of 2 live seats stale"), "stale count must exclude resting seats:\n{rendered}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
