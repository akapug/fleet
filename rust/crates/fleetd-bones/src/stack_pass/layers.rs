
use fleetd_infra::filecache::FileStamp;
use super::{fab_items, fmt_g, queue_coverage, queue_hold, summarize_fab, FabSettings, LayerState, QueueCoverage, QueueHold, StackItem};
use crate::clock::{hold, Body, Ctx, Mount, Outcome};
use crate::kernel::secs;
use crate::settings::{fab_off, file_values, value, NO_FAB};
use crate::Bones;
use fleetd_infra::time::ago_words;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read as _, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The ledger registration the layers look is mounted on (ledger/duty5.jsonl, interval `stack.fab_look_s`).
pub const LOOK: &str = "timer:kernel:tick:stack-fab";
/// One git or capacity answer read whole up to this many bytes.
const READ_CAP: usize = 16 << 20;

/// One source: the layers' settings as this look read them and the look's time, to the reading or why it did not read.
pub type Read<T> = Arc<dyn Fn(&LayerSettings, f64) -> Result<T, String> + Send + Sync>;

/// A closure as a source (its signature inferred from the bound, so a binding needs no annotations).
pub fn source<T, F>(f: F) -> Read<T>
where
    F: Fn(&LayerSettings, f64) -> Result<T, String> + Send + Sync + 'static,
{
    Arc::new(f)
}

/// The fab shell-binding probe's answer: `(Some(true), line)` binds, `(Some(false), line)` refuses, `(None, why)`
/// could not ask (UNKNOWN, never broken).
pub type BindProbe = (Option<bool>, String);

/// The sources the composition binds; a None source leaves its layer UNMEASURED, naming that nothing is bound.
#[derive(Clone, Default)]
pub struct Sources {
    /// fabd's capacity.read reply (the object `fab capacity --json` prints).
    pub fab: Option<Read<Value>>,
    /// The `fab whoami` shell-binding probe (`stack.fab.shell_probe`, `stack.fab.probe_cwd`, `stack.fab_timeout_s`).
    pub fab_bind: Option<Read<BindProbe>>,
    pub land: Option<Read<LandPace>>,
    pub live: Option<Read<LiveLag>>,
    pub seat_releases: Option<Read<SeatReleases>>,
    pub routes: Option<Read<Unanswered>>,
    pub tokens: Option<Read<super::TokensReading>>,
    pub comms: Option<Read<Vec<super::CommsSeat>>>,
    pub memory: Option<Read<super::Read<Vec<super::Read<super::CarryRecord>>>>>,
    /// The memory layer's fold-window leg: every live seat's newest session transcript bytes.
    pub session_sizes: Option<Read<super::Read<Vec<super::SessionSize>>>>,
    /// The hub layer's seat memory leg: every live seat's process memory beside its family's ceiling.
    pub seat_memory: Option<Read<Vec<super::SeatMemory>>>,
    pub esteem: Option<Read<super::Read<super::EsteemReading>>>,
    pub lanes: Option<Read<Lanes>>,
    pub rooms: Option<Read<Rooms>>,
    pub settings_owed: Option<Read<SettingsOwed>>,
    pub default_off: Option<Read<DefaultOffCensus>>,
}

/// The settings reader exceptions still owed on the follower's `origin/main`, and the ref they were counted on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsOwed {
    pub n: u64,
    /// The tree read: `origin/main` at its sha. Empty names no tree.
    pub tree: String,
}

/// How changes land, as the landing system's log says it (fleetd-land pace.rs).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LandPace {
    /// Changes asked for and not answered, and how long the oldest of them waits.
    pub waiting: u64,
    pub oldest_wait_s: Option<f64>,
    /// Changes on main in the last hour, by an ask and by a push past the landing system.
    pub landed_1h: u64,
    pub pushed_1h: u64,
    /// Minutes from ask to main, half of the last 24 hours' within them. None: none landed.
    pub half_min: Option<f64>,
    /// The same of each earlier UTC day, oldest first: what the last 24 hours are read beside.
    pub half_days: Vec<(String, f64)>,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverdueSwitch { pub product: String, pub key: String, pub why: String }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineOffSwitch {
    pub project: String,
    pub key: String,
    pub since: i64,
    pub why: Option<String>,
    pub overdue: bool,
}

/// The default-off switch census over the shipped catalogs against live settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DefaultOffCensus {
    pub switches: u64,
    /// Whether the dates bind this box, in the census's own words.
    pub judged: String,
    /// The whole reading where they do not (a box that does not build fleet): a plain fact with no bar.
    pub plain: Option<String>,
    pub overdue: Vec<OverdueSwitch>,
    pub engine: Vec<EngineOffSwitch>,
    pub source: String,
    /// Which tree the census read: the catalogs this binary shipped with.
    pub tree: String,
    pub readiness: Option<readiness::Reading>,
}

/// The tree a settings count read, as the item's own reading tail: the owed count reads a moving ref (`origin/main` at
/// its sha), the default-off count the tree whose catalogs this binary baked in. Nothing reads as a tree, and a count
/// that names none says so in those words.
fn tree_words(tree: &str) -> String {
    if tree.trim().is_empty() { "tree unnamed by its source".to_owned() } else { format!("tree {tree}") }
}

pub mod readiness;

/// The live release against origin/main: commits main took that the release lacks, and the commit time of main's first
/// land past the release (first-parent), None when the window does not read.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveLag { pub release: String, pub main: String, pub behind: u64, pub since: Option<f64>, pub source: String,
    /// While `release` is on trial: the release that live still names, and since when.
    pub trial: Option<(String, f64)> }

/// Live seats' effective releases against the live release (`fleet q stack` Layer 4): each seat's release read from the
/// surfaces it runs fleet code through now (fleetd_seats::record::seat_release_surfaces), never its launch record alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatReleases {
    pub live_release: String,
    pub checked: u64,
    /// Seats a surface pins to another release: (seat, release, surface).
    pub off_release: Vec<(String, String, String)>,
    /// Seats no surface could be read for: (seat, why).
    pub unknown: Vec<(String, String)>,
    /// The same seats by harness family, each family's counts.
    pub families: Vec<(String, FamilyReleases)>,
    pub source: String,
}

/// One harness family's live seats by what their surfaces resolve to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FamilyReleases {
    /// Every surface resolves through the estate's live link.
    pub following: u64,
    /// A surface names a release outright, and it is the live one.
    pub pinned_live: u64,
    pub off: u64,
    pub unread: u64,
}

/// `by family: claude-native 9 (9 follow live); vendor-cli/agy 2 (1 follow live, 1 off)`, or nothing with no families.
fn family_words(families: &[(String, FamilyReleases)]) -> String {
    let rows: Vec<String> = families
        .iter()
        .map(|(family, c)| {
            let parts: Vec<String> = [(c.following, "follow live"), (c.pinned_live, "pinned on live"), (c.off, "off"), (c.unread, "unread")]
                .iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, what)| format!("{n} {what}"))
                .collect();
            format!("{family} {} ({})", c.following + c.pinned_live + c.off + c.unread, parts.join(", "))
        })
        .collect();
    if rows.is_empty() { String::new() } else { format!("; by family: {}", rows.join("; ")) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unanswered { pub verbs: u64, pub top: Vec<(String, u64)>, pub source: String, pub excused: u64 }

/// The most bytes one look reads of one front recorder hour file (deadlines.rs READ_MAX).
const RETRY_READ_MAX: u64 = 8 << 20;
/// Maximum recorder hour files kept indexed at once (the routes window is 60 min; 4 covers boundary overlap).
const RETRY_HOURS_CAP: usize = 4;
/// Hard cap on indexed `(caller_id, route_key)` entries per hour file before falling back to direct scan.
const RETRY_INDEX_MAX_ENTRIES: usize = 16_384;
/// Maximum CLI word prefix length indexed from `values.words` for `cli.run` records.
const RETRY_CLI_MAX_WORDS: usize = 8;

/// Incremental per-hour index of `answer_ok == true` front-recorder calls: shared across ALL pending timeout
/// rows so N timeouts in the same hour read the multi-MiB hour file ONCE instead of N times.
#[derive(Debug, Default)]
struct HourScan {
    stamp: Option<FileStamp>,
    offset: u64,
    /// `(caller_id, encoded_route) -> newest `at`` seen with `answer_ok == true` up to `offset`.
    latest: HashMap<(String, String), f64>,
    /// True if `latest` hit `RETRY_INDEX_MAX_ENTRIES`; caller falls back to direct bounded scan so no answer is lost.
    overflowed: bool,
}

impl HourScan {
    fn reset(&mut self) {
        self.stamp = None;
        self.offset = 0;
        self.latest.clear();
        self.overflowed = false;
    }

    fn record_line(&mut self, line: &str) {
        if !line.contains("\"answer_ok\"") {
            return;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else { return };
        if r.get("answer_ok") != Some(&Value::Bool(true)) {
            return;
        }
        let Some(at) = r.get("at").and_then(Value::as_f64).filter(|t| t.is_finite()) else { return };
        let principal = r.get("principal").and_then(Value::as_str).filter(|s| !s.is_empty());
        let seat = r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty());
        if principal.is_none() && seat.is_none() {
            return;
        }
        let mut routes: Vec<String> = Vec::new();
        let Some(op) = r.get("op").and_then(Value::as_str) else { return };
        if op == "cli.run" {
            let Some(verb) = r.get("verb").and_then(Value::as_str).filter(|v| !v.is_empty()) else { return };
            routes.push(format!("c:{verb}"));
            if let Some(words) = r.pointer("/values/words").and_then(Value::as_array) {
                if words.first().and_then(Value::as_str) == Some(verb) {
                    let mut prefix = verb.to_owned();
                    for word in words.iter().skip(1).take(RETRY_CLI_MAX_WORDS - 1) {
                        let Some(w) = word.as_str() else { break };
                        prefix.push(' ');
                        prefix.push_str(w);
                        routes.push(format!("c:{prefix}"));
                    }
                }
            }
        } else if let Some((domain, action)) = op.split_once('.') {
            if matches!(domain, "work" | "task") && !action.is_empty() {
                routes.push(format!("n:{domain}.{action}"));
            }
        }
        if routes.is_empty() {
            return;
        }
        let mut callers = [principal, seat];
        if callers[0] == callers[1] {
            callers[1] = None;
        }
        for caller in callers.into_iter().flatten() {
            for route in &routes {
                let key = (caller.to_owned(), route.clone());
                if let Some(prev) = self.latest.get_mut(&key) {
                    if at > *prev {
                        *prev = at;
                    }
                } else if self.latest.len() < RETRY_INDEX_MAX_ENTRIES {
                    self.latest.insert(key, at);
                } else {
                    self.overflowed = true;
                }
            }
        }
    }

    /// Advance this hour's index by at most `read_max` newly appended bytes.
    /// Reads 0 bytes when the file's `FileStamp` is unchanged and `offset == len`; resets fail-closed from 0 on
    /// inode swap, truncation, or same-length in-place overwrite.
    fn advance(&mut self, path: &Path, read_max: u64) {
        let Some(pre) = FileStamp::of_file(path) else {
            self.reset();
            return;
        };
        if let Some(prev) = self.stamp {
            if prev.dev != pre.dev || prev.ino != pre.ino || pre.len < self.offset {
                self.reset();
            } else if pre.len == self.offset {
                if prev == pre {
                    return;
                }
                // Same-length in-place overwrite moved mtime/ctime: reset fail-closed and re-index from 0.
                self.reset();
            }
        }
        let mut f = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => {
                self.reset();
                return;
            }
        };
        let Ok(meta) = f.metadata() else {
            self.reset();
            return;
        };
        if !meta.is_file() {
            self.reset();
            return;
        }
        let post = FileStamp::from_meta(&meta);
        if let Some(prev) = self.stamp {
            if prev.dev != post.dev || prev.ino != post.ino || post.len < self.offset {
                self.reset();
            }
        }
        if post.len == self.offset && self.stamp == Some(post) {
            return;
        }
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(self.offset)).is_err() || f.take(read_max).read_to_end(&mut buf).is_err() {
            return;
        }
        let whole = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for raw in buf[..whole].split(|b| *b == b'\n') {
            if let Ok(line) = std::str::from_utf8(raw) {
                self.record_line(line);
            }
        }
        self.offset = self.offset.saturating_add(whole as u64);
        self.stamp = Some(post);
    }

    fn has_answer(&self, ids: &[String], route_keys: &[String], after: f64) -> bool {
        for id in ids {
            for rk in route_keys {
                if self.latest.get(&(id.clone(), rk.clone())).is_some_and(|&at| at > after) {
                    return true;
                }
            }
        }
        false
    }
}

/// Canonical index keys that match `same_route_verb(r, event)`.
fn route_keys_for_event(event: &str) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(route) = event.strip_prefix("fleet ").or_else(|| event.strip_prefix("fab ")) {
        if route.split(' ').next().is_some_and(|w| !w.is_empty()) {
            keys.push(format!("c:{route}"));
        }
    }
    let mut parts = event.split(' ');
    if let (Some("fab"), Some(domain @ ("work" | "task")), Some(action), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        if !action.is_empty() {
            keys.push(format!("n:{domain}.{action}"));
        }
    }
    keys
}

/// The front recorder's answered calls (fleetd-front recorder.rs: `<fleet global>/.state/frontrecord/<hour>.jsonl`, one
/// line per call the front answered, with the caller's principal and seat ids), read for one question: was the caller
/// of a socket-timeout row answered later for that verb? Each hour file keeps ONE shared incremental cursor and index,
/// so N pending timeout rows scan each hour file once (reading only newly appended bytes on later looks); an answer
/// once found stays found. A row leaving the ledger's hour leaves this too.
#[derive(Debug)]
pub struct RetryRecord {
    folder: PathBuf,
    answered: HashSet<(u64, String, String)>,
    hours: BTreeMap<i64, HourScan>,
    read_max: u64,
}

impl RetryRecord {
    /// Over the recorder's folder.
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        RetryRecord {
            folder: folder.into(),
            answered: HashSet::new(),
            hours: BTreeMap::new(),
            read_max: RETRY_READ_MAX,
        }
    }

    /// Bound each look's read per hour file to `read_max` bytes (`stack.routes.retry_read_bytes`). A smaller bound
    /// spreads a long hour file over more looks; the shared cursor advances to the last whole line read.
    pub fn with_read_max(mut self, read_max: u64) -> Self {
        self.read_max = read_max.clamp(1, RETRY_READ_MAX);
        self
    }

    /// Whether the recorder holds the same verb answered ok (`answer_ok` true) after `after` (epoch s) whose principal or seat
    /// id is one of `ids`. `key` names the row (its ts in ms, seat and ledger verb). No ids (a seat the identities do not name)
    /// is never answered, and nothing is kept for it, so a seat enrolled later is read then.
    fn answered_after(
        &mut self,
        key: (u64, String, String),
        ids: &[String],
        after: f64,
        now: f64,
        advanced_hours: &mut HashSet<i64>,
    ) -> bool {
        if self.answered.contains(&key) {
            return true;
        }
        if ids.is_empty() {
            return false;
        }
        let route_keys = route_keys_for_event(&key.2);
        if route_keys.is_empty() {
            return false;
        }
        let start_hour = (after / 3600.0).floor() as i64;
        let end_hour = (now / 3600.0).floor() as i64;
        let mut h = start_hour;
        let mut steps = 0usize;
        while h <= end_hour && steps < 24 {
            let hour_start = (h as f64) * 3600.0;
            let path = self.folder.join(format!("{}.jsonl", super::deadlines::hour_of(hour_start)));
            let scan = self.hours.entry(h).or_default();
            if advanced_hours.insert(h) {
                scan.advance(&path, self.read_max);
            }
            let hit = if scan.has_answer(ids, &route_keys, after) {
                true
            } else if scan.overflowed {
                answered_in(&path, 0, ids, &key.2, after, self.read_max).0
            } else {
                false
            };
            if hit {
                self.answered.insert(key);
                return true;
            }
            h += 1;
            steps += 1;
        }
        false
    }

    fn prune_hours(&mut self, active_hours: &HashSet<i64>, now: f64) {
        let now_hour = (now / 3600.0).floor() as i64;
        self.hours.retain(|h, _| active_hours.contains(h) || *h >= now_hour - 1);
        while self.hours.len() > RETRY_HOURS_CAP {
            let Some(&oldest) = self.hours.keys().next() else { break };
            self.hours.remove(&oldest);
        }
    }
}

/// The ledger names the client route. workread.go and taskread.go send native ops, not cli.run.
/// For cli.run the recorder's `verb` is only words[0]; it cannot prove a longer route by itself.
fn same_route_verb(r: &Value, event: &str) -> bool {
    let Some(op) = r.get("op").and_then(Value::as_str) else { return false };
    if op == "cli.run" {
        let Some(route) = event.strip_prefix("fleet ").or_else(|| event.strip_prefix("fab ")) else { return false };
        let Some(verb) = r.get("verb").and_then(Value::as_str) else { return false };
        if verb.is_empty() || route.split(' ').next() != Some(verb) { return false; }
        if route == verb { return true; }
        // Only allowlisted request values carry the remaining words; `fields` holds byte counts.
        let Some(words) = r.pointer("/values/words").and_then(Value::as_array) else { return false };
        return route.split(' ').enumerate().all(|(i, word)| words.get(i).and_then(Value::as_str) == Some(word));
    }
    let Some((domain, action)) = op.split_once('.') else { return false };
    matches!(domain, "work" | "task") && !action.is_empty()
        && event.split(' ').eq(["fab", domain, action])
}

/// (an answered call from `ids` after `after` in this hour file from `offset` on, the offset its complete lines reach).
/// A missing file holds no call; a file shorter than `offset` was replaced and is read from its start.
fn answered_in(path: &Path, offset: u64, ids: &[String], verb: &str, after: f64, read_max: u64) -> (bool, u64) {
    // An unreadable hour file excuses nothing: the timeout row stays counted, which is the safe answer for an alert.
    let mut f = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(_unreadable_or_missing) => return (false, offset),
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let start = if len < offset { 0 } else { offset };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.take(read_max).read_to_end(&mut buf).is_err() {
        return (false, start);
    }
    let whole = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    for line in buf[..whole].split(|b| *b == b'\n') {
        let Ok(line) = std::str::from_utf8(line) else { continue };
        if !ids.iter().any(|id| line.contains(id.as_str())) {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
        let is = |k: &str| r.get(k).and_then(Value::as_str).is_some_and(|v| ids.iter().any(|id| id == v));
        if r.get("at").and_then(Value::as_f64).is_some_and(|at| at > after)
            && r.get("answer_ok") == Some(&Value::Bool(true))
            && (is("principal") || is("seat"))
            && same_route_verb(&r, verb)
        {
            return (true, start + whole as u64);
        }
    }
    (false, start + whole as u64)
}

/// The routes reading from the NO ANSWER ledger's hour as the board reads it (fleetd-console `unanswered_at`): its verb
/// rows, less each row the client wrote on its own socket timeout (the hour's `verb_timeouts`, [ts ms, verb, seat])
/// whose caller had that verb answered later in `record`; `ids_of` names a seat's principal and seat ids.
pub fn routes_reading(ledger: &Value, record: &mut RetryRecord, ids_of: impl Fn(&str) -> Vec<String>, now: f64) -> Result<Unanswered, String> {
    let m60 = ledger.pointer("/windows/m60").ok_or_else(|| ledger.get("why").and_then(Value::as_str).unwrap_or("unread").to_owned())?;
    let verbs = m60.get("verbs").and_then(Value::as_u64).ok_or_else(|| "the ledger's hour counts no verbs".to_owned())?;
    let mut top: Vec<(String, u64)> = m60.get("verbs_by_event").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|p| Some((p.get(0)?.as_str()?.to_owned(), p.get(1)?.as_u64()?)))
        .collect();
    let source = ledger.pointer("/files/0/path").and_then(Value::as_str).unwrap_or("the NO ANSWER ledger").to_owned();
    let mut rows = HashSet::new();
    let mut advanced_hours = HashSet::new();
    let mut excused = 0u64;
    for row in m60.get("verb_timeouts").and_then(Value::as_array).into_iter().flatten() {
        let (Some(ts_ms), Some(verb), Some(seat)) =
            (row.get(0).and_then(Value::as_f64), row.get(1).and_then(Value::as_str), row.get(2).and_then(Value::as_str))
        else { continue };
        if seat.is_empty() || verb.trim().is_empty() {
            continue;
        }
        let key = (ts_ms as u64, seat.to_owned(), verb.to_owned());
        rows.insert(key.clone());
        if record.answered_after(key, &ids_of(seat), ts_ms / 1000.0, now, &mut advanced_hours) {
            excused += 1;
            if let Some(n) = top.iter_mut().find(|(v, _)| v == verb) {
                n.1 = n.1.saturating_sub(1);
            }
        }
    }
    top.retain(|(_, n)| *n > 0);
    record.answered.retain(|k| rows.contains(k));
    record.prune_hours(&advanced_hours, now);
    Ok(Unanswered { verbs: verbs.saturating_sub(excused), top, source, excused })
}

/// Lane refs not merged into origin/main, and those untouched past the abandoned line (name, last commit time).
#[derive(Clone, Debug, PartialEq)]
pub struct Lanes { pub unmerged: u64, pub abandoned: Vec<(String, f64)>, pub source: String }

/// The finished rooms the work-gc step left on the disk over a day after they last moved (its own record), and when that
/// step last ran and last worked.
#[derive(Clone, Debug, PartialEq)]
pub struct Rooms {
    pub standing: u64,
    pub bytes: u64,
    /// Rooms whose size no pass has walked yet, and rooms that did not say whether they landed.
    pub unmeasured: u64,
    pub unread: u64,
    pub oldest: Option<(String, f64)>,
    pub ok_at: Option<f64>,
    /// The time the latest pass itself ran: the record's own clock, which stands even when the pass refused rooms.
    pub ran_at: Option<f64>,
    /// Rooms the latest pass collected, summed over the repositories it judged.
    pub collected: u64,
    /// The rooms the latest pass walked over the repositories it named.
    pub walked: u64,
    pub refused: Vec<(String, u64)>,
    pub failing: Option<String>,
    pub source: String,
}

impl Rooms {
    /// When the latest pass worked, or None when none on record has. A pass that ran and collected rooms worked, and so
    /// did one that had nothing to collect: the refusals it named are told beside it, not as a failed pass. A pass that
    /// cannot run at all (no clock of its own, or one that collected nothing although rooms stood to take) did not work,
    /// and its last fully-ok pass stands for it.
    pub fn worked_at(&self) -> Option<f64> {
        match self.ran_at {
            Some(ran) if self.collected > 0 || self.walked == 0 => Some(ran),
            _ => self.ok_at,
        }
    }
}

/// The work-gc step's record in `<global>/.state/gcloop.json`.
pub fn gc_rooms(global: PathBuf) -> Read<Rooms> {
    source(move |_, _| {
        let path = global.join(".state/gcloop.json");
        let bytes = fleetd_infra::filecache::read_bounded(&path, READ_CAP as u64)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let step = doc.pointer("/steps/work-gc").ok_or("the gc loop has no work-gc record")?;
        let landed = step.get("landed").ok_or("the work-gc step has not counted its landed rooms yet")?;
        let n = |k: &str| landed.get(k).and_then(Value::as_u64).ok_or_else(|| format!("its landed count has no {k}"));
        let at = landed.get("at").and_then(Value::as_f64).ok_or("its landed count has no time")?;
        let oldest = landed.get("rows").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|r| Some((r.get("path")?.as_str()?.to_owned(), at - r.get("idle_s")?.as_f64()?)))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let ok = step.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let counts = step.get("counts").and_then(Value::as_object).map_or((0, 0), |rows| {
            rows.values().fold((0, 0), |(collected, walked), row| {
                let pick = |k: &str| row.get(k).and_then(Value::as_u64).unwrap_or(0);
                (collected + pick("collected"), walked + pick("rooms"))
            })
        });
        let mut refused: Vec<(String, u64)> = Vec::new();
        for r in step.get("refusals").and_then(Value::as_array).into_iter().flatten() {
            let reason = r.get("reason").and_then(Value::as_str).unwrap_or("no reason recorded").to_owned();
            match refused.iter_mut().find(|(why, _)| *why == reason) {
                Some((_, n)) => *n += 1,
                None => refused.push((reason, 1)),
            }
        }
        let ran_at = step.get("ran_at").or_else(|| step.get("last_pass")).and_then(Value::as_f64);
        Ok(Rooms {
            standing: n("rooms")?, bytes: n("bytes")?, unmeasured: n("unmeasured")?, unread: n("unread")?, oldest,
            ok_at: step.get("last_ok").and_then(Value::as_f64),
            ran_at, collected: counts.0, walked: counts.1, refused,
            failing: (!ok).then(|| step.get("error").and_then(Value::as_str).unwrap_or("no reason recorded").chars().take(160).collect()),
            source: format!("{} steps.work-gc", path.display()),
        })
    })
}

/// The layers' settings, read at each look and each page (settings.rs specs).
#[derive(Clone, Debug, PartialEq)]
pub struct LayerSettings {
    pub look_s: f64,
    pub fab_timeout_s: f64,
    pub capacity_argv: Vec<String>,
    /// `forge.fab_cli` is empty: this box uses no fab, so nothing here asks it.
    pub fab_off: bool,
    pub held_cores_max_pct: f64,
    pub held_excludes_stated_bookings: bool,
    pub idle_claimed_max_pct: f64,
    pub land_oldest_wait_max_min: f64,
    pub land_p50_max_min: f64,
    pub abandoned_after_h: f64,
    pub abandoned_max: u64,
    /// `stack.work.landed_rooms_max`: landed rooms that may stand over a day, and `stack.work.gc_ok_max_h`: hours since the
    /// pass that takes them last worked.
    pub landed_rooms_max: u64,
    pub gc_ok_max_h: f64,
    pub lane_refs: Vec<String>,
    /// `stack.fab.probe_cwd`: the registered checkout the `fab whoami` probe runs from; empty: the project
    /// `console.fabd_client_root` is bound to in the fleet registry.
    pub fab_probe_cwd: String,
    /// `stack.fab.shell_probe`: false, or no fab here (`fab_off`), runs no probe and shows no `fab client binds` item.
    pub fab_shell_probe: bool,
    /// `stack.fab.shell_seen_s`: seconds back the fab binding sensor compares seats' own fab calls.
    pub fab_shell_seen_s: f64,
    /// Bars and owners of record for Maslow layers `tokens`, `comms`, `memory`, and `esteem`.
    pub needs: super::NeedsSettings,
}

/// Seconds between fab/layers look passes (`stack.fab_look_s`).
pub(crate) const FAB_LOOK_S: f64 = 60.0;
/// Timeout in seconds for fab capacity queries (`stack.fab_timeout_s`).
const FAB_TIMEOUT_S: f64 = 10.0;
/// Maximum share of fab cores held by unbooked jobs (`stack.fab.held_cores_max_pct`).
const FAB_HELD_CORES_MAX_PCT: f64 = 25.0;
/// Hours without activity before a worktree counts as abandoned (`stack.work.abandoned_after_h`).
const WORK_ABANDONED_AFTER_H: f64 = 24.0;
/// Maximum allowed abandoned worktrees before flagging broken (`stack.work.abandoned_max`).
const WORK_ABANDONED_MAX: u64 = 0;
/// Maximum allowed landed worktrees still standing over a day (`stack.work.landed_rooms_max`).
const WORK_LANDED_ROOMS_MAX: u64 = 0;
/// Maximum hours since the last healthy worktree GC pass (`stack.work.gc_ok_max_h`).
const WORK_GC_OK_MAX_H: f64 = 4.0;

impl LayerSettings {
    pub fn read(values: &Map<String, Value>) -> Result<LayerSettings, String> {
        let num = |key: &str| value(values, key).map(|v| v.as_f64().unwrap_or_default());
        let words = |key: &str| {
            value(values, key).map(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default())
        };
        Ok(LayerSettings {
            look_s: FAB_LOOK_S,
            fab_timeout_s: FAB_TIMEOUT_S,
            capacity_argv: words("stack.fab.capacity_argv")?,
            fab_off: fab_off(values),
            held_cores_max_pct: FAB_HELD_CORES_MAX_PCT,
            held_excludes_stated_bookings: true,
            idle_claimed_max_pct: 90.0,
            land_oldest_wait_max_min: num("stack.land.oldest_wait_max_min")?,
            land_p50_max_min: num("stack.land.p50_max_min")?,
            abandoned_after_h: WORK_ABANDONED_AFTER_H,
            abandoned_max: WORK_ABANDONED_MAX,
            landed_rooms_max: WORK_LANDED_ROOMS_MAX,
            gc_ok_max_h: WORK_GC_OK_MAX_H,
            lane_refs: vec!["refs/remotes/origin/lane/".to_owned()],
            fab_probe_cwd: value(values, "stack.fab.probe_cwd")?.as_str().unwrap_or_default().trim().to_owned(),
            fab_shell_probe: !fab_off(values),
            fab_shell_seen_s: 600.0,
            needs: super::NeedsSettings::from_values(values),
        })
    }

    pub fn defaults() -> LayerSettings {
        LayerSettings::read(&Map::new()).expect("the named defaults are within their own bounds")
    }

    /// A reading older than four looks is no reading (the hub's rule, look.rs `Hub::items`).
    fn max_age_s(&self) -> f64 { 4.0 * self.look_s }
}

/// One source's last look: when it was asked, its last good reading with that look's time, and why the latest did not read.
#[derive(Clone, Debug, PartialEq)]
pub struct Taken<T> { pub asked: f64, pub good: Option<(f64, T)>, pub why: Option<String> }

impl<T> Taken<T> {
    fn absorb(prev: Option<Taken<T>>, at: f64, got: Result<T, String>) -> Taken<T> {
        match got {
            Ok(v) => Taken { asked: at, good: Some((at, v)), why: None },
            Err(why) => Taken { asked: at, good: prev.and_then(|p| p.good), why: Some(why) },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceCost {
    pub source: &'static str,
    pub cpu_ms: f64,
    pub read_bytes: Option<u64>,
}

/// What the layers look holds (in the hub's held reading): each bound source's last look; `bound` false before a mount.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerReads {
    pub bound: Bound,
    pub settings: Option<LayerSettings>,
    pub fab: Option<Taken<Value>>,
    pub fab_bind: Option<Taken<BindProbe>>,
    pub land: Option<Taken<LandPace>>,
    pub live: Option<Taken<LiveLag>>,
    pub seat_releases: Option<Taken<SeatReleases>>,
    pub routes: Option<Taken<Unanswered>>,
    pub tokens: Option<Taken<super::TokensReading>>,
    pub comms: Option<Taken<Vec<super::CommsSeat>>>,
    pub memory: Option<Taken<super::Read<Vec<super::Read<super::CarryRecord>>>>>,
    pub session_sizes: Option<Taken<super::Read<Vec<super::SessionSize>>>>,
    pub seat_memory: Option<Taken<Vec<super::SeatMemory>>>,
    pub esteem: Option<Taken<super::Read<super::EsteemReading>>>,
    pub lanes: Option<Taken<Lanes>>,
    pub rooms: Option<Taken<Rooms>>,
    pub settings_owed: Option<Taken<SettingsOwed>>,
    pub default_off: Option<Taken<DefaultOffCensus>>,
    pub costs: Vec<SourceCost>,
    /// Why the latest look's settings did not read (the layers then keep their last readings, aging).
    pub error: Option<String>,
}

/// Which sources the composition bound (a bound source not yet looked at reads "no look yet").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bound {
    pub fab: bool,
    pub fab_bind: bool,
    pub land: bool,
    pub live: bool,
    pub seat_releases: bool,
    pub routes: bool,
    pub tokens: bool,
    pub comms: bool,
    pub memory: bool,
    pub session_sizes: bool,
    pub seat_memory: bool,
    pub esteem: bool,
    pub lanes: bool,
    pub rooms: bool,
    pub settings_owed: bool,
    pub default_off: bool,
}

fn unread(item: &str, reading: impl Into<String>, bar: impl Into<String>) -> StackItem {
    StackItem::new(item, LayerState::Unmeasured, reading, bar)
}

/// The good reading of a source fresh enough to judge, or the item reading UNMEASURED that says why not.
fn fresh<'a, T>(bound: bool, taken: &'a Option<Taken<T>>, what: &str, max_age_s: f64, now: f64) -> Result<(f64, &'a T), String> {
    if !bound {
        return Err(format!("no {what} source is bound on this front"));
    }
    let Some(t) = taken else { return Err(format!("{what}: no look yet")) };
    let why = t.why.as_deref().map(|w| format!(": {w}")).unwrap_or_default();
    match &t.good {
        None => Err(format!("{what} unread{why}")),
        Some((at, _)) if now - at > max_age_s => Err(format!("{what} last read {} ago{why}", ago_words(now - at))),
        Some((at, v)) => Ok((*at, v)),
    }
}

fn pct(n: f64, of: f64) -> f64 { if of > 0.0 { 100.0 * n / of } else { 0.0 } }

/// Nearest-rank p95 of the waits, or None for no waits.
fn p95(waits: &[f64]) -> Option<f64> {
    if waits.is_empty() { return None; }
    let mut ranked = waits.to_vec();
    ranked.sort_by(f64::total_cmp);
    let idx = ((ranked.len() as f64 * 0.95).ceil() as usize).clamp(1, ranked.len()) - 1;
    ranked.get(idx).copied()
}

/// Lowest possible nearest-rank p95 if up to `hidden` unseen jobs are fab-held with 0s wait.
/// Returns `None` if `hidden` unseen 0s waits can pull the p95 rank below every visible wait.
fn p95_lower_bound(waits: &[f64], hidden: usize) -> Option<f64> {
    if waits.is_empty() { return None; }
    let total = waits.len().saturating_add(hidden);
    let idx = ((total as f64 * 0.95).ceil() as usize).clamp(1, total) - 1;
    if idx < hidden { return None; }
    let mut ranked = waits.to_vec();
    ranked.sort_by(f64::total_cmp);
    ranked.get(idx - hidden).copied()
}

fn nodes(reply: &Value) -> Vec<&Value> {
    reply.get("nodes").and_then(Value::as_array).map(|a| a.iter().filter(|n| !n.get("excluded").and_then(Value::as_bool).unwrap_or(false)).collect()).unwrap_or_default()
}

fn host(n: &Value) -> &str { n.get("host").and_then(Value::as_str).unwrap_or("?") }

/// A stated booking on node `n`, as its info line: a book hold of the whole node (fabd's `whole`, or, from a fabd that
/// does not say, its cores at least the node's total), not yielded, with a named holder and an end after `now`. An
/// expired booking, one with no end or no holder, a yielded or partial one, and any other hold is no stated booking.
fn stated_booking(n: &Value, holds: &[Value], now: f64) -> Option<String> {
    let total = n.get("total_cores").and_then(Value::as_f64).filter(|t| *t > 0.0);
    holds.iter().find_map(|h| {
        let holder = h.get("holder").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
        let end = h.get("expires_at").and_then(Value::as_f64).filter(|e| *e > now)?;
        let whole = match h.get("whole").and_then(Value::as_bool) {
            Some(w) => w,
            None => matches!((h.get("cores").and_then(Value::as_f64), total), (Some(c), Some(t)) if c >= t),
        };
        let yielded = h.get("yielded").is_some_and(|y| y.as_bool().unwrap_or(!y.is_null()));
        (h.get("source").and_then(Value::as_str) == Some("book") && whole && !yielded)
            .then(|| format!("{} booked whole for {holder} until {} (info)", host(n), clock_words(end, now)))
    })
}

/// A day in seconds: an end within one of `now` reads as a clock alone, unambiguous on the page.
const DAY_S: f64 = 86_400.0;

/// An end as the page reads it: `HH:MMZ` inside a day of `now`, else its UTC date too.
fn clock_words(at: f64, now: f64) -> String {
    let ts = fleetd_infra::time::epoch_ts_f64(at); // YYYY-MM-DDTHH:MM:SSZ
    let (date, clock) = (ts.get(..10).unwrap_or(""), ts.get(11..16).unwrap_or(""));
    if at - now < DAY_S { format!("{clock}Z") } else { format!("{date} {clock}Z") }
}

/// Validated mature-job CPU reading on one node: `(mature_claimed, mature_used, young_jobs, young_claimed)`.
/// Fails closed (`None`) on any population mismatch or non-`young` telemetry fault (`busy_samples < mature_jobs`).
fn node_mature_meter(m: &Value, jobs: u64, c: f64) -> Option<(f64, f64, u64, f64)> {
    if m["jobs"].as_u64() != Some(jobs) || m["claimed"]["cores"].as_f64() != Some(c) {
        return None;
    }
    let busy_samples = m["busy_samples"].as_u64()?;
    if m["state"] == "LIVE" && busy_samples == jobs {
        if m.get("young_jobs").and_then(Value::as_u64).is_some_and(|y| y > 0)
            || m.get("mature_jobs").and_then(Value::as_u64).is_some_and(|mj| mj != jobs)
        {
            return None;
        }
        let used = m["used"]["cores"].as_f64().filter(|b| b.is_finite() && *b >= 0.0)?;
        return Some((c, used, 0, 0.0));
    }
    let mature_jobs = m.get("mature_jobs")?.as_u64()?;
    let young_jobs = m.get("young_jobs")?.as_u64().filter(|&y| y > 0)?;
    if mature_jobs.checked_add(young_jobs) != Some(jobs) || busy_samples != mature_jobs {
        return None;
    }
    let mature_claimed = m.get("mature_claimed_cores")?.as_f64().filter(|v| v.is_finite() && *v >= 0.0)?;
    let young_claimed = m.get("young_claimed_cores")?.as_f64().filter(|v| v.is_finite() && *v >= 0.0)?;
    if (mature_claimed + young_claimed - c).abs() > 1e-6 {
        return None;
    }
    let mature_used = if mature_jobs == 0 {
        if mature_claimed > 1e-6 { return None; }
        match m.get("mature_used_cores") {
            None | Some(Value::Null) => 0.0,
            Some(v) => v.as_f64().filter(|b| b.is_finite() && *b == 0.0)?,
        }
    } else {
        if mature_claimed <= 0.0 { return None; }
        m.get("mature_used_cores")?.as_f64().filter(|b| b.is_finite() && *b >= 0.0)?
    };
    Some((mature_claimed, mature_used, young_jobs, young_claimed))
}

pub fn fab_extra_items(fab: &FabSettings, s: &LayerSettings, reply: &Value, now: f64) -> Vec<StackItem> {
    let coverage = queue_coverage(reply);
    let every: Vec<&Value> = reply.get("queued").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    // Only fab-held waits are fab's: a job held by its caller's own pin (or a booked pinned node) is the caller's wait.
    let (queued, caller_held): (Vec<&Value>, Vec<&Value>) = every.into_iter().partition(|q| matches!(queue_hold(q), QueueHold::Fab));
    let waits: Vec<f64> = queued.iter().filter_map(|q| q.get("waited_s").and_then(Value::as_f64)).filter(|w| w.is_finite() && *w >= 0.0).collect();
    let wait_limit_s = fab.queue_wait_max_min * 60.0;
    let wait_bar = format!("p95 < {}m", fmt_g(fab.queue_wait_max_min));
    // A line with hidden jobs whose longest wait is under the bar: no wait in it, seen or not, can break one.
    let short_line = matches!(&coverage, QueueCoverage::Partial(sq) if sq.all_under(wait_limit_s).is_some());
    let wait = match &coverage {
        QueueCoverage::Legacy | QueueCoverage::Complete(_) => match (queued.len(), p95(&waits)) {
            (0, _) => StackItem::new("queue wait p95", LayerState::Ok, "0 queued", wait_bar),
            (n, _) if waits.len() < n => unread("queue wait p95", format!("{} of {n} queued jobs carry no waited_s", n - waits.len()), wait_bar),
            (n, Some(p)) => StackItem::new(
                "queue wait p95", if p >= wait_limit_s { LayerState::Broken } else { LayerState::Ok },
                format!("{} over {n} queued", ago_words(p)), wait_bar,
            ),
            (_, None) => unread("queue wait p95", "no wait read", wait_bar),
        },
        QueueCoverage::Partial(sq) => match &sq.class {
            Some(cls) if cls.fab_count == 0 => StackItem::new(
                "queue wait p95", LayerState::Ok,
                format!("0 fab-queued ({} caller-held of {} site-queued, {} hidden)", cls.caller_held_count, sq.count, sq.hidden),
                wait_bar,
            ),
            Some(cls) => match cls.fab_p95_s {
                Some(p) => StackItem::new(
                    "queue wait p95", if p >= wait_limit_s { LayerState::Broken } else { LayerState::Ok },
                    format!("{} over {} fab-queued ({} hidden of {} site-queued)", ago_words(p), cls.fab_count, sq.hidden, sq.count),
                    wait_bar,
                ),
                None => unread("queue wait p95", format!("no wait read; {} hidden of {} site-queued", sq.hidden, sq.count), wait_bar),
            },
            None if short_line => StackItem::new(
                "queue wait p95", LayerState::Ok,
                format!("at most {}, the longest of {} site-queued ({} hidden)", ago_words(sq.oldest_s.unwrap_or(0.0)), sq.count, sq.hidden),
                wait_bar,
            ),
            None => match (queued.len(), p95(&waits)) {
                (0, _) => unread(
                    "queue wait p95",
                    format!("0 visible fab-queued; {} hidden of {} site-queued (wait detail missing, site p95 and hold class unknown)", sq.hidden, sq.count),
                    wait_bar,
                ),
                (n, _) if waits.len() < n => unread(
                    "queue wait p95",
                    format!("{} of {n} visible fab-queued jobs carry no waited_s; {} hidden of {} site-queued", n - waits.len(), sq.hidden, sq.count),
                    wait_bar,
                ),
                (n, Some(vis_p)) => match p95_lower_bound(&waits, sq.hidden) {
                    Some(lb) if lb >= wait_limit_s => StackItem::new(
                        "queue wait p95", LayerState::Broken,
                        format!(">= {} (visible p95 {} over {n} fab-queued; {} hidden of {} site-queued)",
                            ago_words(lb), ago_words(vis_p), sq.hidden, sq.count),
                        wait_bar,
                    ),
                    _ => unread(
                        "queue wait p95",
                        format!("visible p95 {} over {n} fab-queued; {} hidden of {} site-queued (wait detail missing, site p95 and hold class unknown)",
                            ago_words(vis_p), sq.hidden, sq.count),
                        wait_bar,
                    ),
                },
                (_, None) => unread(
                    "queue wait p95",
                    format!("no wait read; {} hidden of {} site-queued", sq.hidden, sq.count),
                    wait_bar,
                ),
            },
        },
        QueueCoverage::Invalid(why) => unread(
            "queue wait p95",
            format!("{} visible fab-queued; site queue unreadable: {why}", queued.len()),
            wait_bar,
        ),
    };
    let mut out_caller = Vec::new(); // own item, after the three fab items
    if !caller_held.is_empty() {
        let oldest = caller_held.iter().filter_map(|q| q.get("waited_s").and_then(Value::as_f64)).fold(0.0f64, f64::max);
        let mut callers: Vec<&str> = caller_held.iter().map(|q| q.get("submitted_by").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("caller unknown")).collect();
        callers.sort_unstable();
        callers.dedup();
        out_caller.push(StackItem::new("caller-held waits", LayerState::Ok,
            format!("{} queued job(s) held by their caller's pin, oldest {}; callers: {}", caller_held.len(), ago_words(oldest), callers.join(", ")),
            "not fab's wait: never breaks the layer"));
    } else if let QueueCoverage::Partial(sq) = &coverage {
        if let Some(cls) = sq.class.as_ref().filter(|c| c.caller_held_count > 0) {
            out_caller.push(StackItem::new("caller-held waits", LayerState::Ok,
                format!("{} queued job(s) held by their caller's pin (site-wide, {} hidden), oldest {}",
                    cls.caller_held_count, sq.hidden, ago_words(cls.caller_held_oldest_s.unwrap_or(0.0))),
                "not fab's wait: never breaks the layer"));
        }
    }
    let ns = nodes(reply);
    let up: Vec<&&Value> = ns.iter().filter(|n| n.get("state").and_then(Value::as_str) == Some("UP")).collect();
    let (mut budget, mut held, mut holds, mut unread_holds, mut stated) = (0.0f64, 0.0f64, Vec::new(), Vec::new(), Vec::new());
    for n in &up {
        let hs = n.get("holds").and_then(Value::as_array);
        // A stated booking leaves the claim budget with every hold on its node: the bar judges only holds nobody stated.
        if let Some(b) = hs.and_then(|hs| s.held_excludes_stated_bookings.then(|| stated_booking(n, hs, now)).flatten()) {
            stated.push(b);
            continue;
        }
        budget += n.get("budget_cores").or_else(|| n.get("claim_cores")).and_then(Value::as_f64).unwrap_or(0.0);
        match hs {
            None => unread_holds.push(host(n).to_string()),
            Some(hs) => {
                for h in hs {
                    let c = h.get("cores").and_then(Value::as_f64).unwrap_or(0.0);
                    held += c;
                    holds.push(format!("{} {} ({}, {})", host(n), fmt_g(c), h.get("holder").and_then(Value::as_str).unwrap_or("holder unknown"),
                        h.get("source").and_then(Value::as_str).unwrap_or("source unknown")));
                }
            }
        }
    }
    let held_bar = format!("< {}% of the claim budget", fmt_g(s.held_cores_max_pct));
    let held_pct = pct(held, budget);
    let held_named = if holds.is_empty() { String::new() } else { format!(": {}", holds.iter().take(4).cloned().collect::<Vec<_>>().join("; ")) };
    let held_item = if held_pct >= s.held_cores_max_pct && budget > 0.0 {
        StackItem::new("held cores", LayerState::Broken, format!("{} of {} budget cores ({held_pct:.0}%) held by {} hold(s){held_named}", fmt_g(held), fmt_g(budget), holds.len()), held_bar)
    } else if !unread_holds.is_empty() {
        unread("held cores", format!("{} held of {} budget cores; holds unread on {}", fmt_g(held), fmt_g(budget), unread_holds.join(",")), held_bar)
    } else {
        StackItem::new("held cores", LayerState::Ok, format!("{} of {} budget cores ({held_pct:.0}%) held by {} hold(s){held_named}", fmt_g(held), fmt_g(budget), holds.len()), held_bar)
    };
    let stated_item = (!stated.is_empty()).then(|| StackItem::new("stated bookings", LayerState::Ok, stated.join("; "),
        "a live whole booking with a holder and an end leaves the claim budget (stack.fab.held_excludes_stated_bookings); never breaks the layer"));
    // Raw rates can read even when the grant window is stale or incomplete. Only the
    // live meter validates every job; match its population before charging idle cores.
    let mut meters = HashMap::new();
    for m in reply["meter"]["nodes"].as_array().into_iter().flatten() {
        if let Some(name) = m["node"].as_str().filter(|h| !h.is_empty()) {
            // A repeated host has no unambiguous reading, regardless of row order.
            meters.entry(name).and_modify(|row| *row = None).or_insert(Some(m));
        }
    }
    let (mut claimed, mut idle, mut unread_busy, mut young_jobs_total, mut young_cores_total) =
        (0.0f64, 0.0f64, Vec::new(), 0u64, 0.0f64);
    for n in &up {
        let run = &n["running"];
        let c = run["claimed_cores"].as_f64().unwrap_or(0.0);
        if c <= 0.0 { continue; }
        let busy = n["host"].as_str().and_then(|h| {
            let jobs = run["jobs"].as_u64().filter(|&j| j > 0)?;
            let m = meters.get(h)?.as_ref()?;
            node_mature_meter(m, jobs, c)
        });
        match busy {
            Some((m_claimed, m_used, y_jobs, y_claimed)) => {
                claimed += m_claimed;
                idle += (m_claimed - m_used).max(0.0);
                young_jobs_total += y_jobs;
                young_cores_total += y_claimed;
            }
            None => unread_busy.push(host(n).to_string()),
        }
    }
    let idle_bar = format!("< {}% of claimed cores while a job queues", fmt_g(s.idle_claimed_max_pct));
    let idle_pct = pct(idle, claimed);
    let blind_part = if unread_busy.is_empty() { String::new() } else { format!("; busy unread on {}", unread_busy.join(",")) };
    let young_part = if young_jobs_total > 0 {
        format!("; {young_jobs_total} warming job(s) ({} cores, younger than their meter window)", fmt_g(young_cores_total))
    } else {
        String::new()
    };
    let idle_reading = if claimed == 0.0 && !unread_busy.is_empty() {
        format!("idle share unknown{blind_part}{young_part}")
    } else {
        format!("{} of {} claimed cores idle ({idle_pct:.0}%) on the nodes whose busy reads{blind_part}{young_part}", fmt_g(idle.round()), fmt_g(claimed))
    };
    let over_idle_bar = claimed > 0.0 && idle_pct >= s.idle_claimed_max_pct;
    let idle_item = if !queued.is_empty() {
        let hidden_tail = match &coverage {
            QueueCoverage::Legacy | QueueCoverage::Complete(_) => String::new(),
            QueueCoverage::Partial(sq) => format!(" ({} hidden of {} site-queued)", sq.hidden, sq.count),
            QueueCoverage::Invalid(why) => format!(" (site queue unreadable: {why})"),
        };
        if over_idle_bar {
            StackItem::new("idle claimed cores", LayerState::Broken, format!("{idle_reading} while {} job(s) queue{hidden_tail}", queued.len()), idle_bar)
        } else if !unread_busy.is_empty() {
            unread("idle claimed cores", format!("{idle_reading} while {} job(s) queue{hidden_tail}", queued.len()), idle_bar)
        } else {
            StackItem::new("idle claimed cores", LayerState::Ok, format!("{idle_reading} while {} job(s) queue{hidden_tail}", queued.len()), idle_bar)
        }
    } else {
        match &coverage {
            QueueCoverage::Legacy | QueueCoverage::Complete(_) => {
                if caller_held.is_empty() {
                    StackItem::new("idle claimed cores", LayerState::Ok, format!("{idle_reading}; nothing queued, so no job waits on an idle claim"), idle_bar)
                } else {
                    StackItem::new("idle claimed cores", LayerState::Ok, format!("{idle_reading}; 0 fab-held queued ({} caller-held), so no fab job waits on an idle claim", caller_held.len()), idle_bar)
                }
            }
            QueueCoverage::Partial(sq) => match &sq.class {
                Some(cls) if cls.fab_count > 0 => {
                    let tail = format!("while {} fab-queued ({} hidden of {} site-queued)", cls.fab_count, sq.hidden, sq.count);
                    if over_idle_bar {
                        StackItem::new("idle claimed cores", LayerState::Broken, format!("{idle_reading} {tail}"), idle_bar)
                    } else if !unread_busy.is_empty() {
                        unread("idle claimed cores", format!("{idle_reading} {tail}"), idle_bar)
                    } else {
                        StackItem::new("idle claimed cores", LayerState::Ok, format!("{idle_reading} {tail}"), idle_bar)
                    }
                }
                Some(cls) => StackItem::new(
                    "idle claimed cores", LayerState::Ok,
                    format!("{idle_reading}; 0 fab-held queued ({} caller-held of {} site-queued, {} hidden), so no fab job waits on an idle claim",
                        cls.caller_held_count, sq.count, sq.hidden),
                    idle_bar,
                ),
                None => {
                    if !short_line && (over_idle_bar || !unread_busy.is_empty()) {
                        unread(
                            "idle claimed cores",
                            format!("{idle_reading}; 0 visible fab-queued, {} hidden of {} site-queued (unclassifiable, not charged to fab)", sq.hidden, sq.count),
                            idle_bar,
                        )
                    } else {
                        StackItem::new(
                            "idle claimed cores", LayerState::Ok,
                            format!("{idle_reading}; 0 visible fab-queued, {} hidden of {} site-queued (unclassifiable)", sq.hidden, sq.count),
                            idle_bar,
                        )
                    }
                }
            },
            QueueCoverage::Invalid(why) => {
                if over_idle_bar || !unread_busy.is_empty() {
                    unread("idle claimed cores", format!("{idle_reading}; 0 visible fab-queued, site queue unreadable: {why}"), idle_bar)
                } else {
                    StackItem::new("idle claimed cores", LayerState::Ok, format!("{idle_reading}; 0 visible fab-queued, site queue unreadable: {why}"), idle_bar)
                }
            }
        }
    };
    let mut items = vec![wait, held_item, idle_item];
    items.extend(stated_item);
    items.extend(out_caller);
    items
}

/// Fab never set up here: the client knows no root and the utilization meter never wrote a row.
pub const FAB_NEVER_SET_UP: &str = "this box has no fab root and no usage was ever recorded";

/// `read`, saying [`FAB_NEVER_SET_UP`] for the no-root refusal where `usage` (`.state/utilization.jsonl`) is absent. A
/// root lost after use has rows there, and a file that does not stat is not absent: both keep the refusal.
pub fn fab_never_used(read: Read<Value>, usage: PathBuf) -> Read<Value> {
    source(move |s, now| {
        read(s, now).map_err(|why| {
            let absent = matches!(std::fs::symlink_metadata(&usage), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
            if absent && why.contains("no fabd client root") { FAB_NEVER_SET_UP.to_owned() } else { why }
        })
    })
}

pub fn fab_layer(fab: &FabSettings, s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    if s.fab_off { return vec![StackItem::new("fab", LayerState::Ok, NO_FAB, "-")]; }
    if reads.fab.as_ref().is_some_and(|t| t.good.is_none() && t.why.as_ref().is_some_and(|w| w.contains(FAB_NEVER_SET_UP))) {
        return vec![StackItem::new("fab", LayerState::Ok, format!("not set up: {FAB_NEVER_SET_UP}"), "-")];
    }
    if !reads.bound.fab {
        return fab_items(fab, None, None, Some("not read: no stack-fab source is bound on this front (fabd capacity.read every 60s)"), now);
    }
    let Some(t) = &reads.fab else { return fab_items(fab, None, None, Some("no look yet"), now) };
    let Some((at, reply)) = &t.good else { return fab_items(fab, None, None, t.why.as_deref().or(Some("no reading yet")), now) };
    let summary = summarize_fab(reply);
    let mut items = fab_items(fab, Some(&summary), Some(*at), t.why.as_deref(), now);
    if now - at <= fab.max_age_s {
        items.extend(fab_extra_items(fab, s, reply, now));
    }
    if s.fab_shell_probe {
        if let Some((pat, (ok, line))) = reads.fab_bind.as_ref().and_then(|t| t.good.as_ref()) {
            let got = crate::ops_passes::fabbind::FabProbeResult { at: *pat, ok: *ok, line: line.clone() };
            if let Some(it) = crate::ops_passes::fabbind::item(Some(&got), now, fab.max_age_s) {
                let state = match it.state.as_str() { "ok" => LayerState::Ok, "amber" => LayerState::Amber, "broken" => LayerState::Broken, _ => LayerState::Unmeasured };
                items.push(StackItem::new(it.item, state, it.reading, it.bar));
            }
        }
    }
    items
}

pub(super) const P50_LEG: &str = "ask to main, half of 24h";

/// The best three earlier days and the usual of the last seven, for the p50's reading; empty with no earlier day.
fn best_days(days: &[(String, f64)]) -> String {
    let mut best: Vec<&(String, f64)> = days.iter().collect();
    best.sort_by(|a, b| a.1.total_cmp(&b.1));
    let best: Vec<String> = best.iter().take(3).map(|(day, m)| format!("{} {m:.1}m", day.get(5..).unwrap_or(day))).collect();
    let week: Vec<f64> = days.iter().rev().take(7).map(|d| d.1).collect();
    let Some(usual) = crate::land_passes::median(&week) else { return String::new() };
    format!("; best days {}; the usual of the last {} days {usual:.1}m", best.join(", "), week.len())
}

/// The land legs whose number says how bad land is, by leg name. The age of the oldest wait is none: it grows while nothing
/// changes, so a caller asking whether a breach got worse never reads it.
pub(super) fn land_measures(reads: &LayerReads) -> std::collections::BTreeMap<String, f64> {
    let half = reads.land.as_ref().and_then(|t| t.good.as_ref()).and_then(|(_, p)| p.half_min);
    half.filter(|m| m.is_finite()).map(|m| (P50_LEG.to_owned(), m)).into_iter().collect()
}

/// The land and release readers' error where nobody named a checkout: that is not set up, never an unread one.
pub const NO_CHECKOUT_NAMED: &str = "no checkout is named (release.follow.repo is empty)";

/// The land layer: the oldest change that waits, the time from ask to main, and what landed in the last hour.
pub fn land_layer(s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let wait_bar = format!("< {}m", fmt_g(s.land_oldest_wait_max_min));
    let half_bar = format!("< {}m", fmt_g(s.land_p50_max_min));
    let (wait, half, hour) = ("oldest change waiting", P50_LEG, "landed in the last hour");
    let p = match fresh(reads.bound.land, &reads.land, "landing log", s.max_age_s(), now) {
        Err(why) if why.ends_with(NO_CHECKOUT_NAMED) => return vec![StackItem::new("landing", LayerState::Ok, format!("not set up: {NO_CHECKOUT_NAMED}"), "-")],
        Err(why) => return vec![unread(wait, why.clone(), wait_bar), unread(half, why.clone(), half_bar), unread(hour, why, "-")],
        Ok((_, p)) => p,
    };
    let state = |broken: bool| if broken { LayerState::Broken } else { LayerState::Ok };
    let oldest = match p.oldest_wait_s {
        None => StackItem::new(wait, LayerState::Ok, "none waits", wait_bar),
        Some(age) => StackItem::new(wait, state(age >= s.land_oldest_wait_max_min * 60.0), format!("{} of {} waiting", ago_words(age), p.waiting), wait_bar),
    };
    let took = match p.half_min {
        None => unread(half, "none landed by an ask in 24h", half_bar),
        Some(m) => StackItem::new(half, state(m >= s.land_p50_max_min), format!("{m:.1}m{}", best_days(&p.half_days)), half_bar),
    };
    let landed = StackItem::new(hour, LayerState::Ok, format!("{} by an ask, {} pushed past it", p.landed_1h, p.pushed_1h), "-");
    [oldest, took, landed].into_iter().map(|i| i.from_source(&p.source)).collect()
}

pub fn live_layer(max_behind_min: f64, s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let bar = format!("< {}m", fmt_g(max_behind_min));
    let name = "live release behind main";
    let lag = match fresh(reads.bound.live, &reads.live, "release lag", s.max_age_s(), now) {
        Err(why) if why.ends_with(NO_CHECKOUT_NAMED) => StackItem::new(name, LayerState::Ok, format!("not set up: {NO_CHECKOUT_NAMED}"), "-"),
        Err(why) => unread(name, why, bar),
        Ok((_, l)) => {
            let mut rel = l.release.chars().take(10).collect::<String>();
            if let Some((live, since)) = &l.trial { rel.push_str(&format!(" (on trial since {}, live still {})", clock_words(*since, now), live.chars().take(10).collect::<String>())); }
            match (l.behind, l.since) {
                (0, _) => StackItem::new(name, LayerState::Ok, format!("release {rel} level with main (git)"), bar).from_source(&l.source),
                (n, Some(since)) if since <= now => StackItem::new(
                    name, if now - since >= max_behind_min * 60.0 { LayerState::Broken } else { LayerState::Ok },
                    format!("release {rel} {n} commits behind main, since main's first land past it {} ago (git)", ago_words(now - since)), bar,
                ).from_source(&l.source),
                (n, _) => unread(name, format!("release {rel} {n} commits behind, window unread (git)"), bar).from_source(&l.source),
            }
        }
    };
    const SEAT_RELEASE_NAMES_MAX: usize = 8;
    let seats_name = "seats not on the live release";
    let seats_item = match fresh(reads.bound.seat_releases, &reads.seat_releases, "seat releases", s.max_age_s(), now) {
        Err(why) => unread(seats_name, why, "0"),
        Ok((_, sr)) => {
            let rel10: String = sr.live_release.chars().take(10).collect();
            let src = if sr.source.is_empty() { String::new() } else { format!(" ({})", sr.source) };
            let fam = family_words(&sr.families);
            if !sr.off_release.is_empty() {
                let named = sr
                    .off_release
                    .iter()
                    .take(SEAT_RELEASE_NAMES_MAX)
                    .map(|(seat, sha, surface)| format!("{seat}@{} ({surface})", sha.chars().take(10).collect::<String>()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let more = if sr.off_release.len() > SEAT_RELEASE_NAMES_MAX {
                    format!(" and {} more", sr.off_release.len() - SEAT_RELEASE_NAMES_MAX)
                } else {
                    String::new()
                };
                let unk = if sr.unknown.is_empty() { String::new() } else { format!("; {} unread", sr.unknown.len()) };
                StackItem::new(
                    seats_name,
                    LayerState::Broken,
                    format!("{} of {} live seats off {rel10}: {named}{more}{unk}{fam}{src}", sr.off_release.len(), sr.checked),
                    "0",
                )
            } else if !sr.unknown.is_empty() {
                // UNKNOWN only when nothing about a seat read: each names why (never "no release_commit").
                let why = sr
                    .unknown
                    .iter()
                    .take(SEAT_RELEASE_NAMES_MAX)
                    .map(|(seat, why)| format!("{seat} ({why})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                unread(
                    seats_name,
                    format!("0 known off {rel10}, but {} of {} live seats unread: {why}{fam}{src}", sr.unknown.len(), sr.checked),
                    "0",
                )
            } else {
                StackItem::new(seats_name, LayerState::Ok, format!("0 of {} live seats off {rel10}{fam}{src}", sr.checked), "0")
            }
        }
    };
    vec![lag, seats_item]
}

pub fn routes_layer(max_old: u64, s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let bar = format!("<= {max_old}");
    let name = "unanswered verbs 60m";
    vec![match fresh(reads.bound.routes, &reads.routes, "unanswered verbs", s.max_age_s(), now) {
        Err(why) => unread(name, why, bar),
        Ok((_, u)) => {
            let top = u.top.iter().take(6).map(|(v, n)| format!("{v} {n}")).collect::<Vec<_>>().join(", ");
            let named = if top.is_empty() { String::new() } else { format!(": {top}") };
            let excused = match u.excused {
                0 => String::new(),
                1 => " (1 timeout answered on retry)".to_owned(),
                n => format!(" ({n} timeouts answered on retry)"),
            };
            StackItem::new(
                name, if u.verbs > max_old { LayerState::Broken } else { LayerState::Ok },
                format!("{} verb call(s) unserved{named}{excused} (the unanswered-verb record)", u.verbs), bar,
            ).from_source(&u.source)
        }
    }]
}

impl LayerReads {
    // A failed look is not a new sample. In particular a cached zero must not hide an unread source.
    fn debt_now<'a, T>(&self, bound: bool, taken: &'a Option<Taken<T>>, what: &str, now: f64) -> Result<&'a T, String> {
        if let Some(why) = &self.error {
            return Err(format!("{what}: {why}"));
        }
        if let Some(why) = taken.as_ref().and_then(|t| t.why.as_ref()) {
            return Err(format!("{what} unread: {why}"));
        }
        // Let fresh distinguish an unbound front from a bound source awaiting its first look.
        let age = self.settings.as_ref().map_or(0.0, LayerSettings::max_age_s);
        let (_, value) = fresh(bound, taken, what, age, now)?;
        self.settings.as_ref().map(|_| value).ok_or_else(|| format!("{what}: no look yet"))
    }

    fn owed_now(&self, now: f64) -> Result<&SettingsOwed, String> {
        self.debt_now(self.bound.settings_owed, &self.settings_owed, "settings allowances on origin/main", now)
    }

    fn off_now(&self, now: f64) -> Result<&DefaultOffCensus, String> {
        self.debt_now(self.bound.default_off, &self.default_off, "default-off census", now)
    }

    fn engine_overdue_now(&self) -> usize {
        self.default_off.as_ref().and_then(|t| t.good.as_ref()).map_or(0, |c| c.1.engine.iter().filter(|o| o.overdue).count())
    }

    /// The wake consumes exactly the same two readings as the work layer, never the unrelated lane census.
    pub(super) fn settings_counts(&self, now: f64) -> [Option<u64>; 2] {
        [self.owed_now(now).ok().map(|o| o.n), self.off_now(now).ok().map(|c| c.overdue.len() as u64)]
    }
}

/// Layer 6 (`tokens`): live seat pools and account-switch pass cadence.
pub fn tokens_layer(s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let stale_after = s.needs.switch_stale_after_s();
    let bar = format!(
        "no seat walled with no reset stated, none with work on a wall past {}s, switch pass inside {}s",
        fmt_g(s.needs.wall_route_grace_s),
        fmt_g(stale_after)
    );
    match fresh(reads.bound.tokens, &reads.tokens, "seat pools", s.max_age_s(), now) {
        Err(why) => vec![unread("seat pools", why, bar)],
        Ok((_, reading)) => super::tokens_row(reading, &s.needs, now).items,
    }
}

/// Layer 7 (`comms`): live seat wake paths and oldest unanswered addressed rows.
pub fn comms_layer(s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let bar = format!("no live seat DEAF, none owing an addressed row past {}s", fmt_g(s.needs.unanswered_max_s));
    match fresh(reads.bound.comms, &reads.comms, "seat comms", SLOW_LOOKS * s.max_age_s(), now) {
        Err(why) => vec![unread("seat wake and answers", why, bar)],
        Ok((_, seats)) => super::comms_row(seats, &s.needs, now).items,
    }
}

/// Layer 8 (`memory`): recent compaction carry manifests and consumption.
pub fn memory_layer(s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let bar = super::memory_bar(&s.needs);
    let mut items = match fresh(reads.bound.memory, &reads.memory, "memory carry", s.max_age_s(), now) {
        Err(why) => vec![unread("compaction carry", why, bar)],
        Ok((_, carries)) => super::memory_row(carries, &s.needs, now).items,
    };
    // The fold-window leg rides beside the carry item: a seat whose whole fold would exceed the child memory bound
    // shows AMBER (folds from its tail window) or BROKEN (tail fold off or too large) before it needs the fold.
    let fold_bar = "every live seat's session folds whole or from its tail window";
    items.extend(match fresh(reads.bound.session_sizes, &reads.session_sizes, "seat session sizes", SLOW_LOOKS * s.max_age_s(), now) {
        Err(why) => vec![unread("session fold window", why, fold_bar)],
        Ok((_, super::Read::Known(sizes))) => super::fold_window_items(sizes, &s.needs, now),
        Ok((_, super::Read::Unread(why))) => vec![unread("session fold window", why.clone(), fold_bar)],
    });
    items
}

/// The hub layer's `seat process memory` leg, read by the layers look; None on a front that binds no reader of it.
pub fn seat_memory_leg(reads: &LayerReads, now: f64) -> Option<StackItem> {
    if !reads.bound.seat_memory { return None; }
    let max_age_s = reads.settings.as_ref().map_or_else(|| LayerSettings::defaults().max_age_s(), LayerSettings::max_age_s);
    Some(match fresh(true, &reads.seat_memory, "seat process memory", max_age_s, now) {
        Err(why) => unread("seat process memory", why, "each seat under its family's seats.memory_ceiling_mb"),
        Ok((_, seats)) => super::seat_memory_item(seats),
    })
}

/// Layer 9 (`esteem`): trusted claims over `<global>/.state/sensor-trust.json`.
pub fn esteem_layer(s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let bar = format!("<= {} disagreeing sensors", s.needs.esteem_disagree_max);
    match fresh(reads.bound.esteem, &reads.esteem, "sensor trust", s.max_age_s(), now) {
        Err(why) => vec![unread("trusted sensors", why, bar)],
        Ok((_, reading)) => super::esteem_row(reading, &s.needs, now).items,
    }
}

/// The work layer: the work itself, abandoned lanes and the two settings counts.
pub fn work_layer(s: &LayerSettings, reads: &LayerReads, now: f64) -> Vec<StackItem> {
    let lanes_bar = format!("<= {}", s.abandoned_max);
    let lanes = match fresh(reads.bound.lanes, &reads.lanes, "lane refs", s.max_age_s(), now) {
        Err(why) if why.ends_with(NO_CHECKOUT_NAMED) => StackItem::new("abandoned lanes", LayerState::Ok, format!("not set up: {NO_CHECKOUT_NAMED}"), "-"),
        Err(why) => unread("abandoned lanes", why, lanes_bar),
        Ok((_, l)) => {
            let n = l.abandoned.len() as u64;
            let mut oldest: Vec<&(String, f64)> = l.abandoned.iter().collect();
            oldest.sort_by(|a, b| a.1.total_cmp(&b.1));
            let named = oldest.iter().take(4).map(|(r, t)| format!("{r} ({})", ago_words(now - t))).collect::<Vec<_>>().join(", ");
            let more = if oldest.len() > 4 { format!(" and {} more", oldest.len() - 4) } else { String::new() };
            StackItem::new(
                "abandoned lanes", if n > s.abandoned_max { LayerState::Broken } else { LayerState::Ok },
                format!("{n} of {} unmerged lanes untouched {}h or more{}{named}{more} (git lane refs)", l.unmerged, fmt_g(s.abandoned_after_h), if n > 0 { ": oldest " } else { "" }),
                lanes_bar,
            ).from_source(&l.source)
        }
    };
    let rooms_bar = format!("<= {} standing over a day, a pass that worked within {}h", s.landed_rooms_max, fmt_g(s.gc_ok_max_h));
    let rooms = match fresh(reads.bound.rooms, &reads.rooms, "landed rooms", s.max_age_s(), now) {
        Err(why) => unread("landed rooms", why, rooms_bar),
        Ok((_, r)) => {
            let worked_at = r.worked_at();
            let this_pass_worked = r.ran_at.is_some_and(|ran| worked_at == Some(ran));
            let late = worked_at.is_none_or(|t| now - t > s.gc_ok_max_h * 3600.0);
            let gb = r.bytes as f64 / 1e9;
            let unmeasured = if r.unmeasured > 0 { format!(" + {} unmeasured", r.unmeasured) } else { String::new() };
            let unread = if r.unread > 0 { format!("; {} rooms did not answer", r.unread) } else { String::new() };
            let oldest = r.oldest.as_ref().map(|(p, t)| format!("; oldest {p} ({})", ago_words(now - t))).unwrap_or_default();
            let worked = worked_at.map_or_else(|| "no pass on record has worked".to_owned(), |t| format!("last pass that worked {} ago", ago_words(now - t)));
            let did = if r.collected > 0 { format!(", {} collected", r.collected) } else { String::new() };
            let refused = if r.refused.is_empty() { String::new() } else {
                let named = r.refused.iter().map(|(why, n)| format!("{why} ({n})")).collect::<Vec<_>>().join(", ");
                format!(", {} refused: {named}", r.refused.iter().map(|(_, n)| n).sum::<u64>())
            };
            // A pass that worked tells what it refused beside its worked line; only a pass that did not work at all is
            // told as the latest failed.
            let failing = r.failing.as_ref().filter(|_| !this_pass_worked).map(|w| format!(", the latest failed: {w}")).unwrap_or_default();
            StackItem::new(
                "landed rooms", if r.standing > s.landed_rooms_max || late { LayerState::Broken } else { LayerState::Ok },
                format!("{} landed rooms stand over a day, {gb:.1} GB{unmeasured}{oldest}{unread}; {worked}{did}{refused}{failing}", r.standing),
                rooms_bar,
            ).from_source(&r.source)
        }
    };
    let settings_owed = match reads.owed_now(now) {
        Err(why) if why.ends_with(NO_CHECKOUT_NAMED) => StackItem::new("settings owed", LayerState::Ok, format!("not set up: {NO_CHECKOUT_NAMED}"), "-"),
        Err(why) => unread("settings owed", why, "0 owed"),
        Ok(o) => StackItem::new("settings owed", if o.n == 0 { LayerState::Ok } else { LayerState::Broken }, format!("{} owed ({})", o.n, tree_words(&o.tree)), "0 owed"),
    };
    const DEFAULT_OFF_NAMES_MAX: usize = 8;
    let engine_overdue = reads.engine_overdue_now();
    let default_off = match reads.off_now(now) {
        Err(why) => unread("default-off switches", why, "0 overdue"),
        Ok(DefaultOffCensus { plain: Some(plain), source, tree, .. }) => {
            StackItem::new("default-off switches", LayerState::Ok, format!("{plain} ({source}; {})", tree_words(tree)), "-")
        }
        Ok(c) if c.overdue.is_empty() && engine_overdue == 0 => StackItem::new(
            "default-off switches",
            LayerState::Ok,
            format!("{} switches, none overdue; {} ({}; {})", c.switches, c.judged, c.source, tree_words(&c.tree)),
            "0 overdue",
        ),
        Ok(c) => {
            let named = c.overdue.iter().take(DEFAULT_OFF_NAMES_MAX)
                .map(|o| format!("{} {} ({})", o.product, o.key, o.why))
                .collect::<Vec<_>>()
                .join("; ");
            let more = if c.overdue.len() > DEFAULT_OFF_NAMES_MAX {
                format!(" and {} more", c.overdue.len() - DEFAULT_OFF_NAMES_MAX)
            } else {
                String::new()
            };
            let engine_named = c.engine.iter().take(DEFAULT_OFF_NAMES_MAX)
                .map(|o| format!(
                    "{} {} (off since {}; {}{})",
                    o.project,
                    o.key,
                    ago_words(now - o.since as f64),
                    o.why.as_deref().unwrap_or("no reason"),
                    if o.overdue { ", overdue" } else { "" },
                ))
                .collect::<Vec<_>>()
                .join("; ");
            let engine_more = if c.engine.len() > DEFAULT_OFF_NAMES_MAX {
                format!(" and {} more", c.engine.len() - DEFAULT_OFF_NAMES_MAX)
            } else {
                String::new()
            };
            let engine = if c.engine.is_empty() {
                String::new()
            } else {
                format!("; engine: {engine_named}{engine_more}")
            };
            let overdue_n = c.overdue.len() + engine_overdue;
            StackItem::new(
                "default-off switches",
                LayerState::Broken,
                format!("{} of {} overdue: {named}{more}{engine}; {} ({}, {})", overdue_n, c.switches, c.judged, c.source, tree_words(&c.tree)),
                "0 overdue",
            )
        }
    };
    vec![
        unread("the work", "not probed here: it rests on layers 1-9", "-"),
        lanes,
        rooms,
        settings_owed,
        default_off,
        readiness::item(reads, now),
    ]
}

pub fn read_at(layer: &str, reads: &LayerReads) -> Option<f64> {
    fn at<T>(t: &Option<Taken<T>>) -> Option<f64> { t.as_ref().and_then(|t| t.good.as_ref().map(|g| g.0)) }
    let ats = match layer {
        "fab" => vec![at(&reads.fab)],
        "land" => vec![at(&reads.land)],
        "live" => vec![at(&reads.live), at(&reads.seat_releases)],
        "routes" => vec![at(&reads.routes)],
        "tokens" => vec![at(&reads.tokens)],
        "comms" => vec![at(&reads.comms)],
        "memory" => vec![at(&reads.memory), at(&reads.session_sizes)],
        "esteem" => vec![at(&reads.esteem)],
        "work" => vec![at(&reads.lanes), at(&reads.rooms), at(&reads.settings_owed), at(&reads.default_off)],
        _ => vec![],
    };
    ats.into_iter().flatten().reduce(f64::max)
}

// -- The look ---------------------------------------------------------------------------------------------------------

fn timed<T>(costs: &mut Vec<SourceCost>, source: &'static str, read: impl FnOnce() -> T) -> T {
    let from = fleetd_infra::proc::thread_cpu();
    let mark = fleetd_infra::proc::thread_read_mark();
    let got = read();
    // The read delta closes before the second CPU read: a schedstat read's own rchar lands on the next io
    // snapshot, so it stays out of this source's bytes and inside the next one's mark.
    let read_bytes = fleetd_infra::proc::thread_read_delta(mark);
    if let (Some(from), Some(to)) = (from, fleetd_infra::proc::thread_cpu()) {
        costs.push(SourceCost { source, cpu_ms: 1000.0 * to.saturating_sub(from).as_secs_f64(), read_bytes });
    }
    got
}

/// The seats' wake paths and the sizes of their sessions cost more than all other sources together and move slowly:
/// one look in this many reads them, and they stay fresh as many times longer.
const SLOW_LOOKS: f64 = 5.0;

/// Whether a slow source is due at `at`: never read, not read last time, or read that many looks ago (less half a one, for a
/// look that came early).
fn slow_due<T>(held: &Option<Taken<T>>, at: f64, look_s: f64) -> bool {
    held.as_ref().is_none_or(|t| t.why.is_some() || at - t.asked >= (SLOW_LOOKS - 0.5) * look_s)
}

struct Look { state_root: PathBuf, hub: super::look::Held, sources: Sources }

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let at = secs(ctx.now);
        let s = match LayerSettings::read(&file_values(&self.state_root)) {
            Ok(s) => s,
            Err(why) => {
                let held = hold(&self.hub).layers.settings.as_ref().map_or(LayerSettings::defaults().look_s, |s| s.look_s);
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(held.max(1.0)));
                hold(&self.hub).layers.error = Some(why.clone());
                return Outcome::Failed(why);
            }
        };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(s.look_s.max(1.0)));
        let (comms_due, sizes_due) = {
            let held = &hold(&self.hub).layers;
            (slow_due(&held.comms, at, s.look_s), slow_due(&held.session_sizes, at, s.look_s))
        };
        // Each source is read with no lock held: the hub is taken only to fold what they returned.
        let mut costs = Vec::new();
        let fab = self.sources.fab.as_ref().filter(|_| !s.fab_off).map(|f| timed(&mut costs, "fab", || f(&s, at)));
        let fab_bind = if s.fab_shell_probe { self.sources.fab_bind.as_ref().map(|f| timed(&mut costs, "fab_bind", || f(&s, at))) } else { None };
        let land = self.sources.land.as_ref().map(|f| timed(&mut costs, "land", || f(&s, at)));
        let live = self.sources.live.as_ref().map(|f| timed(&mut costs, "live", || f(&s, at)));
        let seat_releases = self.sources.seat_releases.as_ref().map(|f| timed(&mut costs, "seat_releases", || f(&s, at)));
        let routes = self.sources.routes.as_ref().map(|f| timed(&mut costs, "routes", || f(&s, at)));
        let tokens = self.sources.tokens.as_ref().map(|f| timed(&mut costs, "tokens", || f(&s, at)));
        let comms = self.sources.comms.as_ref().filter(|_| comms_due).map(|f| timed(&mut costs, "comms", || f(&s, at)));
        let memory = self.sources.memory.as_ref().map(|f| timed(&mut costs, "memory", || f(&s, at)));
        let session_sizes = self.sources.session_sizes.as_ref().filter(|_| sizes_due).map(|f| timed(&mut costs, "session_sizes", || f(&s, at)));
        let seat_memory = self.sources.seat_memory.as_ref().map(|f| timed(&mut costs, "seat_memory", || f(&s, at)));
        let esteem = self.sources.esteem.as_ref().map(|f| timed(&mut costs, "esteem", || f(&s, at)));
        let lanes = self.sources.lanes.as_ref().map(|f| timed(&mut costs, "lanes", || f(&s, at)));
        let rooms = self.sources.rooms.as_ref().map(|f| timed(&mut costs, "rooms", || f(&s, at)));
        let settings_owed = self.sources.settings_owed.as_ref().map(|f| timed(&mut costs, "settings_owed", || f(&s, at)));
        let default_off = self.sources.default_off.as_ref().map(|f| timed(&mut costs, "default_off", || f(&s, at)));
        costs.sort_by(|a, b| b.cpu_ms.total_cmp(&a.cpu_ms));
        for c in &costs {
            if let Some(bytes) = c.read_bytes {
                ctx.note_read(c.source, bytes);
            }
        }
        let mut hub = hold(&self.hub);
        let before = hub.layers.clone();
        let l = &mut hub.layers;
        if let Some(got) = fab { l.fab = Some(Taken::absorb(l.fab.take(), at, got)); } else if s.fab_off { l.fab = None; }
        if let Some(got) = fab_bind { l.fab_bind = Some(Taken::absorb(l.fab_bind.take(), at, got)); } else if !s.fab_shell_probe { l.fab_bind = None; }
        if let Some(got) = land { l.land = Some(Taken::absorb(l.land.take(), at, got)); }
        if let Some(got) = live { l.live = Some(Taken::absorb(l.live.take(), at, got)); }
        if let Some(got) = seat_releases { l.seat_releases = Some(Taken::absorb(l.seat_releases.take(), at, got)); }
        if let Some(got) = routes { l.routes = Some(Taken::absorb(l.routes.take(), at, got)); }
        if let Some(got) = tokens { l.tokens = Some(Taken::absorb(l.tokens.take(), at, got)); }
        if let Some(got) = comms { l.comms = Some(Taken::absorb(l.comms.take(), at, got)); }
        if let Some(got) = memory { l.memory = Some(Taken::absorb(l.memory.take(), at, got)); }
        if let Some(got) = session_sizes { l.session_sizes = Some(Taken::absorb(l.session_sizes.take(), at, got)); }
        if let Some(got) = seat_memory { l.seat_memory = Some(Taken::absorb(l.seat_memory.take(), at, got)); }
        if let Some(got) = esteem { l.esteem = Some(Taken::absorb(l.esteem.take(), at, got)); }
        if let Some(got) = lanes { l.lanes = Some(Taken::absorb(l.lanes.take(), at, got)); }
        if let Some(got) = rooms { l.rooms = Some(Taken::absorb(l.rooms.take(), at, got)); }
        if let Some(got) = settings_owed { l.settings_owed = Some(Taken::absorb(l.settings_owed.take(), at, got)); }
        if let Some(got) = default_off { l.default_off = Some(Taken::absorb(l.default_off.take(), at, got)); }
        l.costs = costs;
        l.settings = Some(s);
        l.error = None;
        // A look that read the same values again changed nothing but the times.
        let same = |a: &LayerReads, b: &LayerReads| {
            fn v<T: Clone>(t: &Option<Taken<T>>) -> Option<(Option<T>, Option<String>)> { t.as_ref().map(|t| (t.good.as_ref().map(|g| g.1.clone()), t.why.clone())) }
            v(&a.fab) == v(&b.fab) && v(&a.fab_bind) == v(&b.fab_bind) && v(&a.land) == v(&b.land) && v(&a.live) == v(&b.live)
                && v(&a.seat_releases) == v(&b.seat_releases) && v(&a.routes) == v(&b.routes)
                && v(&a.tokens) == v(&b.tokens) && v(&a.comms) == v(&b.comms)
                && v(&a.memory) == v(&b.memory) && v(&a.session_sizes) == v(&b.session_sizes) && v(&a.seat_memory) == v(&b.seat_memory) && v(&a.esteem) == v(&b.esteem)
                && v(&a.lanes) == v(&b.lanes) && v(&a.rooms) == v(&b.rooms)
                && v(&a.settings_owed) == v(&b.settings_owed)
                && v(&a.default_off) == v(&b.default_off) && a.settings == b.settings
        };
        if same(&before, &hub.layers) { Outcome::Unchanged } else { Outcome::Changed }
    }
}

/// Mount the layers look over `hub` (the stack look's held reading, look.rs) with the sources the composition binds.
pub fn mount(bones: &Bones, hub: &super::look::Held, sources: Sources) -> Result<(), String> {
    hold(hub).layers.bound = Bound {
        fab: sources.fab.is_some(),
        fab_bind: sources.fab_bind.is_some(),
        land: sources.land.is_some(),
        live: sources.live.is_some(),
        seat_releases: sources.seat_releases.is_some(),
        routes: sources.routes.is_some(),
        tokens: sources.tokens.is_some(),
        comms: sources.comms.is_some(),
        memory: sources.memory.is_some(),
        session_sizes: sources.session_sizes.is_some(),
        seat_memory: sources.seat_memory.is_some(),
        esteem: sources.esteem.is_some(),
        lanes: sources.lanes.is_some(),
        rooms: sources.rooms.is_some(),
        settings_owed: sources.settings_owed.is_some(),
        default_off: sources.default_off.is_some(),
    };
    let body = Look { state_root: bones.state_root().to_path_buf(), hub: Arc::clone(hub), sources };
    bones.mount(LOOK, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "the stack's layers above the hub: fab capacity, how changes land, the live release against main, unanswered verbs, \
              and lanes, each source the front binds"
            .into(),
        body: Box::new(body),
    })
}


fn run(argv: &[String], dir: Option<&Path>, timeout: Duration) -> Result<String, String> {
    let (bin, args) = argv.split_first().ok_or("no argv")?;
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(d) = dir { cmd.current_dir(d); }
    let shown = argv.join(" ");
    match fleetd_infra::child::capped(&mut cmd, None, timeout, READ_CAP) {
        Err(e) => Err(format!("{shown}: {e}")),
        Ok(b) if !b.finished() => Err(format!("{shown}: no answer in {}s", fmt_g(timeout.as_secs_f64()))),
        Ok(b) if !b.ok() => {
            let said = if b.err.is_empty() { b.out_text() } else { b.err_text() };
            Err(format!("{shown}: {}", said.trim().chars().take(200).collect::<String>()))
        }
        Ok(b) => Ok(b.out_text()),
    }
}

/// fabd's capacity.read through the fab client: `stack.fab.capacity_argv` (default `fab capacity --json`), bounded by
/// `stack.fab_timeout_s`, its answer one JSON object.
/// `fab whoami` from a registered checkout with every `FABD_*` variable unset (crate::ops_passes::fabbind::probe), the
/// fab layer's `fab client binds` item: `stack.fab.probe_cwd`, `stack.fab_timeout_s`.
pub fn fabbind_probe(global: PathBuf) -> Read<BindProbe> {
    Arc::new(move |s: &LayerSettings, _now: f64| Ok(crate::ops_passes::fabbind::probe(&global, &s.fab_probe_cwd, s.fab_timeout_s)))
}

/// Return the most recent fresh `fab capacity --json` object held by the layers look (`layers.fab`)
/// when it was read with the exact same `argv`, had no more recent failure (`why.is_none()`), and is
/// within `1.5 * stack.fab_look_s` (floor 90 s). Returns `None` otherwise so callers fall back live.
pub fn fresh_fab_capacity(hub: &super::look::Held, argv: &[String], now: f64) -> Option<Value> {
    let g = hold(hub);
    let settings = g.layers.settings.as_ref()?;
    if settings.capacity_argv != argv {
        return None;
    }
    let taken = g.layers.fab.as_ref()?;
    if taken.why.is_some() {
        return None;
    }
    let (at, doc) = taken.good.as_ref()?;
    let max_age_s = (settings.look_s * 1.5).max(90.0);
    let age = now - *at;
    (age.is_finite() && (0.0..=max_age_s).contains(&age) && doc.is_object()).then(|| doc.clone())
}

pub fn fab_client() -> Read<Value> {
    Arc::new(|s: &LayerSettings, _now: f64| {
        let out = run(&s.capacity_argv, None, fleetd_infra::time::safe_duration_secs(s.fab_timeout_s.max(1.0)))?;
        match serde_json::from_str::<Value>(&out) {
            Ok(v) if v.is_object() => Ok(v),
            Ok(_) => Err("capacity read: not a JSON object".into()),
            Err(e) => Err(format!("capacity read: invalid JSON: {e}")),
        }
    })
}

// Per thread, not per process: libtest runs this module's tests in parallel, so a sibling test's
// git subprocess must not inflate another test's exact cache count.
#[cfg(test)]
thread_local! {
    static LAYERS_REV_LIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LAYERS_FOR_EACH_REF_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LAYERS_REV_PARSE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn git(repo: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    #[cfg(test)]
    if args.first() == Some(&"rev-list") && args.contains(&"--count") {
        LAYERS_REV_LIST_CALLS.with(|c| c.set(c.get() + 1));
    }
    #[cfg(test)]
    if args.first() == Some(&"for-each-ref") {
        LAYERS_FOR_EACH_REF_CALLS.with(|c| c.set(c.get() + 1));
    }
    #[cfg(test)]
    if args.first() == Some(&"rev-parse") {
        LAYERS_REV_PARSE_CALLS.with(|c| c.set(c.get() + 1));
    }
    let mut argv = vec!["git".to_string()];
    argv.extend(args.iter().map(|a| (*a).to_string()));
    run(&argv, Some(repo), timeout)
}

pub fn git_settings_owed(repo: PathBuf) -> Read<SettingsOwed> {
    let held = Mutex::new(None::<(String, u64)>);
    source(move |s, _| {
        if repo.as_os_str().is_empty() { return Err(NO_CHECKOUT_NAMED.into()); }
        let timeout = fleetd_infra::time::safe_duration_secs(s.fab_timeout_s.max(1.0));
        let main = match fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&repo, "refs/remotes/origin/main") {
            Some(sha) => sha,
            None => git(&repo, &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"], timeout)?.trim().to_owned(),
        };
        let tree = format!("origin/main {}", main.chars().take(10).collect::<String>());
        if let Some((sha, n)) = held.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if *sha == main { return Ok(SettingsOwed { n: *n, tree: tree.clone() }); }
        }
        let object = format!("{main}:checks/settings-readers-allow.json");
        let bytes = git(&repo, &["cat-file", "blob", &object], timeout)?;
        let doc = fleetd_infra::json::decode_strict(bytes.as_bytes()).map_err(|e| format!("{object}: {e}"))?;
        let owed = doc.get("owed").and_then(Value::as_object).ok_or_else(|| format!("{object}: expected an owed mapping"))?;
        if owed.iter().any(|(k, v)| k.trim().is_empty() || v.as_str().is_none_or(|why| why.trim().is_empty())) {
            return Err(format!("{object}: invalid owed key or reason"));
        }
        let n = owed.len() as u64;
        *held.lock().unwrap_or_else(|e| e.into_inner()) = Some((main, n));
        Ok(SettingsOwed { n, tree })
    })
}

/// The release this front runs from (`release`, a commit) against `origin/main` in `repo` (`release.follow.repo`,
/// the checkout the follower builds from): resolves `refs/remotes/origin/main` in-process via `revlist_cache` (zero
/// `git rev-parse` spawns on loose/packed refs) and caches per `(release, main)` so unchanged passes run zero git
/// subprocesses; moving `origin/main` invalidates cleanly.
/// `trial`: of a release on trial, the one live still names and since when.
pub fn git_live(repo: PathBuf, release: String, trial: impl Fn(&str) -> Option<(String, f64)> + Send + Sync + 'static) -> Read<LiveLag> {
    let held: Mutex<Option<(String, u64, Option<f64>)>> = Mutex::new(None);
    Arc::new(move |s: &LayerSettings, _now: f64| {
        // An empty path would read whatever repository this process happens to stand in.
        if repo.as_os_str().is_empty() { return Err(NO_CHECKOUT_NAMED.into()); }
        let t = fleetd_infra::time::safe_duration_secs(s.fab_timeout_s.max(1.0));
        let main = match fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&repo, "refs/remotes/origin/main") {
            Some(sha) => sha,
            None => git(&repo, &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"], t)?.trim().to_string(),
        };
        if let Some((cached_main, behind, since)) = held.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            if *cached_main == main {
                return Ok(LiveLag {
                    release: release.clone(),
                    main,
                    behind: *behind,
                    since: *since,
                    trial: trial(&release),
                    source: format!("git rev-list {}..origin/main in {}", release.chars().take(10).collect::<String>(), repo.display()),
                });
            }
        }
        let range = format!("{release}..{main}");
        let behind = fleetd_infra::revlist_cache::count_one_way(&repo, &release, &main, || {
            git(&repo, &["rev-list", "--count", &range], t)?
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("rev-list --count: {e}"))
        })?;
        let since = if behind == 0 { None } else {
            git(&repo, &["log", "--first-parent", "--format=%ct", &range], t)?.lines().filter_map(|l| l.trim().parse::<f64>().ok()).reduce(f64::min)
        };
        *held.lock().unwrap_or_else(|e| e.into_inner()) = Some((main.clone(), behind, since));
        Ok(LiveLag { release: release.clone(), main, behind, since, trial: trial(&release),
            source: format!("git rev-list {}..origin/main in {}", release.chars().take(10).collect::<String>(), repo.display()) })
    })
}

const GIT_LANES_CACHE_CAP: usize = 8;
const GIT_LANES_MAX_LOOSE_DEPTH: usize = 32;
const GIT_LANES_MAX_LOOSE_ENTRIES: usize = 100_000;
const GIT_LANES_MAX_CACHED_ROWS: usize = 100_000;

fn feed(s: &FileStamp, h: &mut fleetd_infra::crypto::Sha256Run) {
    for part in [s.dev.to_le_bytes(), s.ino.to_le_bytes(), s.len.to_le_bytes()] {
        h.update(&part);
    }
    for part in [s.mtime, s.mtime_nsec, s.ctime, s.ctime_nsec] {
        h.update(&part.to_le_bytes());
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitLanesStamp {
    common_dir: PathBuf,
    origin_main_oid: String,
    packed_refs: Option<FileStamp>,
    loose_tree_hash: String,
}

impl fleetd_infra::heap::HeapSize for GitLanesStamp {
    fn heap_bytes(&self) -> usize {
        self.common_dir
            .heap_bytes()
            .saturating_add(self.origin_main_oid.heap_bytes())
            .saturating_add(self.loose_tree_hash.heap_bytes())
    }
}

struct CachedGitLanes {
    tick: u64,
    stamp: GitLanesStamp,
    rows: Vec<(String, i64)>,
}

impl fleetd_infra::heap::HeapSize for CachedGitLanes {
    fn heap_bytes(&self) -> usize {
        self.stamp.heap_bytes().saturating_add(self.rows.heap_bytes())
    }
}

#[derive(Default)]
struct GitLanesCache {
    tick: u64,
    entries: BTreeMap<Vec<String>, CachedGitLanes>,
}

impl GitLanesCache {
    fn get(&mut self, key: &[String], stamp: &GitLanesStamp) -> Option<&[(String, i64)]> {
        let next = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(key)?;
        if entry.stamp != *stamp {
            return None;
        }
        self.tick = next;
        entry.tick = next;
        Some(&entry.rows)
    }

    fn insert(&mut self, key: Vec<String>, stamp: GitLanesStamp, rows: Vec<(String, i64)>) {
        if !self.entries.contains_key(&key) && self.entries.len() >= GIT_LANES_CACHE_CAP {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(key, CachedGitLanes { tick, stamp, rows });
    }
}

fn safe_lane_ref_prefix(prefix: &str) -> Option<&str> {
    let clean = prefix.trim_end_matches('/');
    if clean.is_empty()
        || clean.starts_with('/')
        || clean.contains(['\0', '\\', '*', '?', '[', '~', '^', ':', '@'])
    {
        return None;
    }
    if clean != "refs" && !clean.starts_with("refs/") {
        return None;
    }
    if !clean.split('/').all(|c| !c.is_empty() && c != "." && c != "..") {
        return None;
    }
    Some(clean)
}

fn feed_bytes(h: &mut fleetd_infra::crypto::Sha256Run, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn walk_loose_ref_path(
    path: &Path,
    rel: &[u8],
    depth: usize,
    seen: &mut usize,
    h: &mut fleetd_infra::crypto::Sha256Run,
) -> Option<()> {
    if depth > GIT_LANES_MAX_LOOSE_DEPTH || *seen >= GIT_LANES_MAX_LOOSE_ENTRIES {
        return None;
    }
    let md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            h.update(b"M");
            feed_bytes(h, rel);
            return Some(());
        }
        Err(_) => return None,
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        return None;
    }
    *seen += 1;
    if ft.is_file() {
        h.update(b"F");
        feed_bytes(h, rel);
        feed(&FileStamp::from_meta(&md), h);
        return Some(());
    }
    if !ft.is_dir() {
        return None;
    }
    h.update(b"D");
    feed_bytes(h, rel);
    feed(&FileStamp::from_meta(&md), h);
    let mut children = Vec::new();
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        children.push((entry.file_name(), entry.path()));
    }
    children.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, child_path) in children {
        let mut child_rel = Vec::with_capacity(rel.len() + 1 + name.as_bytes().len());
        child_rel.extend_from_slice(rel);
        child_rel.push(b'/');
        child_rel.extend_from_slice(name.as_bytes());
        walk_loose_ref_path(&child_path, &child_rel, depth + 1, seen, h)?;
    }
    Some(())
}

fn git_lanes_stamp(repo: &Path, lane_refs: &[String]) -> Option<GitLanesStamp> {
    let (gitdir, common_dir) = fleetd_infra::revlist_cache::gitdirs_no_spawn(repo)?;
    if common_dir.join("reftable").is_dir() {
        return None;
    }
    let origin_main_oid =
        fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, "refs/remotes/origin/main")?;
    let packed_refs = match std::fs::symlink_metadata(common_dir.join("packed-refs")) {
        Ok(md) if md.file_type().is_file() => Some(FileStamp::from_meta(&md)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => return None,
    };
    let mut h = fleetd_infra::crypto::Sha256Run::default();
    let mut seen = 0usize;
    for prefix in lane_refs {
        let clean = safe_lane_ref_prefix(prefix)?;
        h.update(b"C");
        walk_loose_ref_path(&common_dir.join(clean), clean.as_bytes(), 0, &mut seen, &mut h)?;
        if gitdir != common_dir {
            h.update(b"G");
            walk_loose_ref_path(&gitdir.join(clean), clean.as_bytes(), 0, &mut seen, &mut h)?;
        }
    }
    Some(GitLanesStamp {
        common_dir,
        origin_main_oid,
        packed_refs,
        loose_tree_hash: h.hex(),
    })
}

fn parse_git_lanes_rows(out: &str) -> Vec<(String, i64)> {
    let mut rows = Vec::new();
    for line in out.lines() {
        let Some((name, ct)) = line.split_once('\t') else { continue };
        let Ok(ct) = ct.trim().parse::<i64>() else { continue };
        rows.push((name.to_string(), ct));
    }
    rows
}

fn lanes_from_rows(rows: &[(String, i64)], now: f64, abandoned_after_h: f64, source: String) -> Lanes {
    let unmerged = rows.len() as u64;
    let cutoff = abandoned_after_h * 3600.0;
    let mut abandoned = Vec::new();
    for (name, ct) in rows {
        let ct_f = *ct as f64;
        if now - ct_f >= cutoff {
            abandoned.push((name.clone(), ct_f));
        }
    }
    Lanes { unmerged, abandoned, source }
}

/// Lane refs under `stack.work.lane_refs` not merged into origin/main, and those whose last commit is older than
/// `stack.work.abandoned_after_h`: cached against a zero-subprocess repository ref stamp (`common_dir`, `origin/main`
/// OID, `packed-refs` stat, and loose lane-ref tree) so unchanged looks spawn zero `git` subprocesses.
pub fn git_lanes(repo: PathBuf) -> Read<Lanes> {
    let cache = Arc::new(Mutex::new(GitLanesCache::default()));
    let weak = Arc::downgrade(&cache);
    fleetd_infra::heap::register(move || {
        weak.upgrade().map(|c| {
            let r = fleetd_infra::heap::Reading::new(
                "bones.stack_pass.git_lanes",
                "stack_pass/layers.rs:git_lanes",
                "bounded git for-each-ref lanes cache",
            )
            .bound(GIT_LANES_CACHE_CAP);
            vec![r.read(&c, |r, st| r.of(st.entries.len(), &st.entries))]
        })
    });
    Arc::new(move |s: &LayerSettings, now: f64| {
        if repo.as_os_str().is_empty() { return Err(NO_CHECKOUT_NAMED.into()); }
        if s.lane_refs.is_empty() {
            return Err("stack.work.lane_refs names no ref prefix".into());
        }
        let source = format!(
            "git for-each-ref --no-merged origin/main {} in {}",
            s.lane_refs.join(" "),
            repo.display()
        );
        let stamp_before = git_lanes_stamp(&repo, &s.lane_refs);
        if let Some(ref stamp) = stamp_before {
            let mut st = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rows) = st.get(&s.lane_refs, stamp) {
                return Ok(lanes_from_rows(rows, now, s.abandoned_after_h, source));
            }
        }
        let t = fleetd_infra::time::safe_duration_secs(s.fab_timeout_s.max(1.0));
        let mut args = vec![
            "for-each-ref",
            "--no-merged=refs/remotes/origin/main",
            "--format=%(refname:short)%09%(committerdate:unix)",
        ];
        args.extend(s.lane_refs.iter().map(String::as_str));
        let out = git(&repo, &args, t)?;
        let rows = parse_git_lanes_rows(&out);
        if let Some(stamp) = stamp_before {
            if rows.len() <= GIT_LANES_MAX_CACHED_ROWS
                && git_lanes_stamp(&repo, &s.lane_refs).as_ref() == Some(&stamp)
            {
                let mut st = cache.lock().unwrap_or_else(|e| e.into_inner());
                st.insert(s.lane_refs.clone(), stamp, rows.clone());
            }
        }
        Ok(lanes_from_rows(&rows, now, s.abandoned_after_h, source))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p95_is_nearest_rank() {
        assert_eq!(p95(&[]), None);
        assert_eq!(p95(&[5.0]), Some(5.0));
        let waits: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(p95(&waits), Some(19.0));
    }

    #[test]
    fn a_failed_look_keeps_the_last_good_reading_beside_its_why() {
        let first = Taken::absorb(None, 10.0, Ok(1u64));
        let second = Taken::absorb(Some(first), 70.0, Err::<u64, _>("down".to_string()));
        assert_eq!(second.good, Some((10.0, 1)));
        assert_eq!(second.why.as_deref(), Some("down"));
        assert_eq!(second.asked, 70.0);
    }

    #[test]
    fn git_live_caches_rev_list_per_release_main_and_invalidates_when_main_moves() {
        let calls = || LAYERS_REV_LIST_CALLS.with(std::cell::Cell::get);
        let dir = std::env::temp_dir().join(format!(
            "fleet-layers-git-live-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run_g = |args: &[&str]| -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_g(&["init", "-q", "-b", "main"]);
        run_g(&["commit", "--allow-empty", "-q", "-m", "c1"]);
        let rel = run_g(&["rev-parse", "HEAD"]);
        run_g(&["commit", "--allow-empty", "-q", "-m", "c2"]);
        let m1 = run_g(&["rev-parse", "HEAD"]);
        run_g(&["update-ref", "refs/remotes/origin/main", &m1]);

        let settings = LayerSettings::defaults();
        let reader = git_live(dir.clone(), rel, |_| None);
        let rp_before = LAYERS_REV_PARSE_CALLS.with(std::cell::Cell::get);
        let before = calls();
        let first = reader(&settings, 100.0).expect("first read");
        assert_eq!(first.behind, 1);
        let after_first = calls();
        assert_eq!(after_first - before, 1, "first pass runs rev-list --count once");

        let second = reader(&settings, 120.0).expect("second read");
        assert_eq!(second.behind, 1);
        assert_eq!(
            calls(),
            after_first,
            "second pass on unchanged (release, main) must run 0 rev-list --count calls"
        );
        assert_eq!(
            LAYERS_REV_PARSE_CALLS.with(std::cell::Cell::get),
            rp_before,
            "git_live must resolve refs/remotes/origin/main without spawning git rev-parse"
        );

        run_g(&["commit", "--allow-empty", "-q", "-m", "c3"]);
        let m2 = run_g(&["rev-parse", "HEAD"]);
        run_g(&["update-ref", "refs/remotes/origin/main", &m2]);
        let third = reader(&settings, 140.0).expect("third read");
        assert_eq!(third.behind, 2, "moving origin/main must invalidate and recount");
        assert_eq!(
            calls(),
            after_first + 1,
            "moving origin/main must run rev-list --count once"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_git_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleet-layers-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git_at(dir: &Path, args: &[&str], ts: Option<i64>) -> String {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        if let Some(secs) = ts {
            let date = format!("{secs} +0000");
            cmd.env("GIT_COMMITTER_DATE", &date).env("GIT_AUTHOR_DATE", &date);
        }
        let out = cmd.output().expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn git_lanes_caches_unchanged_repo_and_recomputes_abandoned_without_spawning_git() {
        let calls = || LAYERS_FOR_EACH_REF_CALLS.with(std::cell::Cell::get);
        let dir = temp_git_dir("git-lanes-cache");
        let t0: i64 = 1_760_000_000;
        run_git_at(&dir, &["init", "-q", "-b", "main"], None);
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "m1"], Some(t0 - 10 * 3600));
        let m1 = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/main", &m1], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/lane/merged", &m1], None);

        run_git_at(&dir, &["checkout", "-q", "-b", "lane-old", &m1], None);
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "old"], Some(t0 - 30 * 3600));
        let old = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/lane/old", &old], None);

        run_git_at(&dir, &["checkout", "-q", "-b", "lane-fresh", &m1], None);
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "fresh"], Some(t0 - 2 * 3600));
        let fresh = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/lane/fresh", &fresh], None);

        let settings = LayerSettings::defaults();
        let reader = git_lanes(dir.clone());
        let before = calls();
        let first = reader(&settings, t0 as f64).expect("first read");
        assert_eq!(first.unmerged, 2);
        assert_eq!(first.abandoned, vec![("origin/lane/old".to_string(), (t0 - 30 * 3600) as f64)]);
        let after_first = calls();
        assert_eq!(after_first - before, 1, "first pass spawns git for-each-ref once");

        let second = reader(&settings, (t0 + 60) as f64).expect("second read");
        assert_eq!(second, first);
        assert_eq!(
            calls(),
            after_first,
            "second pass on unchanged repo must spawn 0 git for-each-ref subprocesses"
        );

        let later = reader(&settings, (t0 + 25 * 3600) as f64).expect("later read");
        assert_eq!(later.unmerged, 2);
        assert_eq!(
            later.abandoned,
            vec![
                ("origin/lane/fresh".to_string(), (t0 - 2 * 3600) as f64),
                ("origin/lane/old".to_string(), (t0 - 30 * 3600) as f64),
            ],
            "advancing now must recompute abandoned_after_h from cache"
        );
        assert_eq!(
            calls(),
            after_first,
            "recomputing abandoned_after_h at a later timestamp must spawn 0 git subprocesses"
        );

        let registered = fleetd_infra::heap::registered();
        // The registry is process-wide: sibling tests hold readers under the same owner, some still empty. Read every
        // one of them; the first in the list need not be this test's.
        let readings: Vec<_> = registered.iter().filter(|r| r.owner == "bones.stack_pass.git_lanes").collect();
        assert!(!readings.is_empty(), "bones.stack_pass.git_lanes must be registered in fleetd_infra::heap");
        assert!(readings.iter().all(|r| r.bound.is_some()), "cache reading must report a finite bound");
        assert!(readings.iter().any(|r| r.entries >= 1), "cache reading must report live entries");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_lanes_invalidates_on_ref_changes_packed_refs_and_main_move() {
        let calls = || LAYERS_FOR_EACH_REF_CALLS.with(std::cell::Cell::get);
        let dir = temp_git_dir("git-lanes-invalidate");
        let t0: i64 = 1_760_000_000;
        run_git_at(&dir, &["init", "-q", "-b", "main"], None);
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "m1"], Some(t0 - 48 * 3600));
        let m1 = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/main", &m1], None);

        let settings = LayerSettings::defaults();
        let reader = git_lanes(dir.clone());

        // Missing refs/remotes/origin/lane directory still caches empty result cleanly.
        let c0 = calls();
        let empty1 = reader(&settings, t0 as f64).expect("empty1");
        assert_eq!(empty1.unmerged, 0);
        assert_eq!(calls(), c0 + 1);
        let empty2 = reader(&settings, (t0 + 60) as f64).expect("empty2");
        assert_eq!(empty2.unmerged, 0);
        assert_eq!(calls(), c0 + 1, "missing lane dir must cache 0-spawn hit");

        // Adding a loose lane ref invalidates immediately.
        run_git_at(&dir, &["checkout", "-q", "-b", "lane-a", &m1], None);
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "a1"], Some(t0 - 30 * 3600));
        let a1 = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/lane/a", &a1], None);
        let added = reader(&settings, t0 as f64).expect("after add");
        assert_eq!(added.unmerged, 1);
        assert_eq!(added.abandoned.len(), 1);
        assert_eq!(calls(), c0 + 2, "adding a loose lane ref must invalidate");
        assert_eq!(reader(&settings, t0 as f64).expect("hit after add"), added);
        assert_eq!(calls(), c0 + 2);

        // Updating a loose lane ref invalidates and refreshes committerdate.
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "a2"], Some(t0 - 600));
        let a2 = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/lane/a", &a2], None);
        let updated = reader(&settings, t0 as f64).expect("after update");
        assert_eq!(updated.unmerged, 1);
        assert!(updated.abandoned.is_empty(), "updated lane must no longer be abandoned");
        assert_eq!(calls(), c0 + 3, "updating a loose lane ref must invalidate");

        // Adding a second lane and packing refs invalidates on packed-refs change, then hits cache.
        run_git_at(&dir, &["checkout", "-q", "-b", "lane-b", &m1], None);
        run_git_at(&dir, &["commit", "--allow-empty", "-q", "-m", "b1"], Some(t0 - 30 * 3600));
        let b1 = run_git_at(&dir, &["rev-parse", "HEAD"], None);
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/lane/b", &b1], None);
        run_git_at(&dir, &["pack-refs", "--all"], None);
        let packed = reader(&settings, t0 as f64).expect("after pack-refs");
        assert_eq!(packed.unmerged, 2);
        assert_eq!(packed.abandoned, vec![("origin/lane/b".to_string(), (t0 - 30 * 3600) as f64)]);
        assert_eq!(calls(), c0 + 4, "pack-refs must invalidate");
        assert_eq!(reader(&settings, t0 as f64).expect("hit after pack-refs"), packed);
        assert_eq!(calls(), c0 + 4, "packed-refs unchanged must hit cache");

        // Deleting a packed lane ref invalidates.
        run_git_at(&dir, &["update-ref", "-d", "refs/remotes/origin/lane/b"], None);
        let deleted = reader(&settings, t0 as f64).expect("after delete");
        assert_eq!(deleted.unmerged, 1);
        assert!(deleted.abandoned.is_empty());
        assert_eq!(calls(), c0 + 5, "deleting a lane ref must invalidate");

        // Advancing origin/main so lane/a is merged invalidates immediately.
        run_git_at(&dir, &["update-ref", "refs/remotes/origin/main", &a2], None);
        let merged = reader(&settings, t0 as f64).expect("after main move");
        assert_eq!(merged.unmerged, 0);
        assert!(merged.abandoned.is_empty());
        assert_eq!(calls(), c0 + 6, "moving origin/main must invalidate");
        assert_eq!(reader(&settings, t0 as f64).expect("hit after main move"), merged);
        assert_eq!(calls(), c0 + 6);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_lanes_never_caches_errors() {
        let calls = || LAYERS_FOR_EACH_REF_CALLS.with(std::cell::Cell::get);
        let not_repo = temp_git_dir("git-lanes-not-repo");
        let settings = LayerSettings::defaults();
        let reader = git_lanes(not_repo.clone());
        let c0 = calls();
        assert!(reader(&settings, 1000.0).is_err(), "non-git dir must fail closed");
        assert!(reader(&settings, 1060.0).is_err(), "second read on non-git dir must still fail");
        assert_eq!(calls(), c0 + 2, "errors must never be cached");
        let _ = std::fs::remove_dir_all(&not_repo);

        // Missing origin/main fails closed, never caches the error, and recovers once origin/main appears.
        let repo = temp_git_dir("git-lanes-recover");
        let t0: i64 = 1_760_000_000;
        run_git_at(&repo, &["init", "-q", "-b", "main"], None);
        run_git_at(&repo, &["commit", "--allow-empty", "-q", "-m", "m1"], Some(t0 - 3600));
        let m1 = run_git_at(&repo, &["rev-parse", "HEAD"], None);
        let r2 = git_lanes(repo.clone());
        let c1 = calls();
        assert!(r2(&settings, t0 as f64).is_err(), "missing origin/main must fail");
        assert!(r2(&settings, (t0 + 60) as f64).is_err(), "missing origin/main must not cache error");
        assert_eq!(calls(), c1 + 2, "failed git for-each-ref must not be cached");

        run_git_at(&repo, &["update-ref", "refs/remotes/origin/main", &m1], None);
        let ok1 = r2(&settings, (t0 + 120) as f64).expect("recovers once origin/main exists");
        assert_eq!(ok1.unmerged, 0);
        assert_eq!(calls(), c1 + 3);
        let ok2 = r2(&settings, (t0 + 180) as f64).expect("cached after recovery");
        assert_eq!(ok2.unmerged, 0);
        assert_eq!(calls(), c1 + 3);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn wave11a_fresh_fab_capacity_requires_matching_argv_no_error_and_freshness() {
        let hub = std::sync::Arc::new(std::sync::Mutex::new(super::super::look::Hub::default()));
        let argv = vec!["fab".to_owned(), "capacity".to_owned(), "--json".to_owned()];
        assert!(fresh_fab_capacity(&hub, &argv, 1000.0).is_none(), "unbound hub returns None");

        {
            let mut g = hub.lock().unwrap();
            let mut s = LayerSettings::defaults();
            s.look_s = 60.0;
            s.capacity_argv = argv.clone();
            g.layers.settings = Some(s);
            g.layers.fab = Some(Taken {
                asked: 1000.0,
                good: Some((1000.0, serde_json::json!({"nodes": [], "placement": {"queued": 4}}))),
                why: None,
            });
        }
        let hit = fresh_fab_capacity(&hub, &argv, 1060.0).expect("fresh within 1.5 * look_s");
        assert_eq!(hit["placement"]["queued"], serde_json::json!(4));

        // Different argv declines.
        let other = vec!["/custom/fab".to_owned(), "capacity".to_owned(), "--json".to_owned()];
        assert!(fresh_fab_capacity(&hub, &other, 1060.0).is_none(), "mismatched argv must decline");

        // Stale past 1.5 * look_s (90 s) declines.
        assert!(fresh_fab_capacity(&hub, &argv, 1091.0).is_none(), "stale reading must decline");

        // Clock skew (now < at) declines.
        assert!(fresh_fab_capacity(&hub, &argv, 999.0).is_none(), "negative age must decline");

        // Latest probe error declines even when an older `good` reading is retained.
        {
            let mut g = hub.lock().unwrap();
            g.layers.fab = Some(Taken {
                asked: 1060.0,
                good: Some((1000.0, serde_json::json!({"nodes": []}))),
                why: Some("fab timeout".to_owned()),
            });
        }
        assert!(fresh_fab_capacity(&hub, &argv, 1065.0).is_none(), "recent failure must decline to live fallback");
    }
}
