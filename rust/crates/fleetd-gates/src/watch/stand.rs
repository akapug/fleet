//! The watch over every landing system that stands on this machine: what stands still in it, and what is red on its main.
//!
//! It reads their logs and nothing else, on a clock of its own: a job hung on another one dies with that one. A look reads
//! each log once, only what was written since the last look. Three readers ask what it holds: the incidents `land-still` and
//! `main-red` (fleetd-housekeeping), `fleet q main` with `fleet q lands` (gate 5 of the console's board reads those), and
//! `fleet q waits`. A part that stands still is also told to the seat of the landing by the look that finds it.

use super::{lane_reds, requests, Binds, Conf};
use crate::land::ports::RoomPost;
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::pct;
use fleetd_bones::work_passes::clock_day_hm;
use fleetd_bones::Bones;
use fleetd_infra::filecache::{settled_file_at, FileStamp};
use fleetd_infra::time::Zone;
use fleetd_land::desk::{branch_of, seat_of};
use fleetd_land::heads::{self, hunted, OpenRed, WatchShown};
use fleetd_land::kinds::{Change, Fault, Oid, Refusal};
use fleetd_land::project::Kept;
use fleetd_land::speed::{SpeedSamples, LAND_WINDOW, OUT_WINDOW, ROUND_WINDOW, WEEK_MS};
use fleetd_land::watch::Silent;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

pub const WATCH: &str = "timer:kernel:tick:land-watch";
/// With the engine's own limit a dead part is told within ten minutes.
const EVERY: Duration = Duration::from_secs(60);
/// A watch that has not looked for so long is silent itself.
const LOOK_S: f64 = 300.0;
const DAY_S: f64 = 86_400.0;
/// Every part beats once a minute. Longer without a row nothing stood that could have seen a red.
const QUIET_S: f64 = 600.0;
/// Nobody hunts a red for this long: it is told.
const RED_LIES_MS: u64 = 600_000;
/// So many lines of a red check's job go with the telling of it.
const TOLD_LINES: usize = 12;
/// Max source lines inspected from a finding's reported line (covers multi-line expressions).
const BLAME_SPAN: usize = 16;
/// Upper bound on one git blame or tree lookup in a project's land store.
const BLAME_LIMIT: Duration = Duration::from_secs(15);
/// Test seam (goal/12): `ls-tree` reads the blame path has spawned, keyed by (store, commit) so a
/// parallel test's reads never count against this one, so a test can prove that the missed paths of
/// one commit share a single tree read.
#[cfg(test)]
static LS_TREE_READS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
#[cfg(test)]
fn ls_tree_reads(store: &Path, commit: &str) -> usize {
    LS_TREE_READS
        .lock()
        .unwrap()
        .iter()
        .filter(|(s, c)| s == store && c == commit)
        .count()
}
/// Max uncached prior lint job logs read in one cold-start backward walk to locate when a finding first appeared.
const PREV_LOG_PROBE_MAX: usize = 16;
/// What the way out owes is read from the whole log, and this often.
const OWES_MS: u64 = 600_000;
/// A landing-speed metric over this multiple of its own 7-day baseline for `SLOW_LOOKS` consecutive looks is told once.
const SLOW_FACTOR: f64 = 1.5;
/// And by at least this many minutes: a landing of 42 s where the week has 30 keeps nobody waiting.
const SLOW_LEAST_MIN: f64 = 1.0;
const SLOW_LOOKS: u32 = 2;
/// A told speed spell is retold only after the metric has been well for this long (fault 1).
const HOUR_MS: u64 = 3_600_000;
const TOLD_PARTS_INCOMPLETE: u64 = 3;
const KEPT_MAIN: &str = "_global/.state/land-main-last.json";
const KEPT_MAIN_VERSION: u32 = 1;
/// Maximum age of a kept disk reading served before the first live look after start: older is UNKNOWN.
const KEPT_MAIN_MAX_AGE_S: f64 = 1800.0;
/// Maximum clock-skew tolerance ahead of `now` for a kept reading; further in the future is invalid -> UNKNOWN.
const KEPT_MAIN_MAX_FUTURE_S: f64 = 60.0;
/// Bounded read/write cap for the kept snapshot on disk.
const KEPT_MAIN_MAX_BYTES: u64 = 1 << 20;

pub type Held = Arc<Mutex<Stands>>;

const NOT_TESTED_COUNT_AFTER_S: f64 = 1800.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NotTestedBar {
    pub max_landings: usize,
    pub max_age_s: f64,
}

impl Default for NotTestedBar {
    fn default() -> Self {
        Self { max_landings: 20, max_age_s: 7200.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MainBars {
    /// Minutes from a test's first red on main to its green seen there, at the half and at nine of ten.
    pub half_min: f64,
    pub nine_min: f64,
    /// Share of the minutes with no red test on main.
    pub no_red_pct: f64,
    /// Red spells over 15 minutes.
    pub spells: u64,
}

impl Default for MainBars {
    fn default() -> Self {
        Self { half_min: 3.0, nine_min: 8.0, no_red_pct: 90.0, spells: 3 }
    }
}

#[derive(Debug, Clone)]
struct NotTested {
    since: Option<Oid>,
    landings: usize,
    age_min: u64,
    first_untested_ms: u64,
}

impl NotTested {
    fn spell_key(&self) -> String {
        self.since
            .as_ref()
            .map_or_else(|| format!("none-{}", self.first_untested_ms), |c| c.as_str().to_owned())
    }

    fn lead(&self, name: &str, head: &str) -> String {
        let noun = if self.landings == 1 { "landing" } else { "landings" };
        match &self.since {
            Some(since) => format!(
                "main of {name} is NOT TESTED since {}, {} {noun} behind main (main at {head}, oldest untested {} min ago)",
                since.as_str().get(..12).unwrap_or_default(),
                self.landings,
                self.age_min,
            ),
            None => format!(
                "main of {name} is NOT TESTED (no whole round has ended yet), {} {noun} on main (main at {head}, oldest untested {} min ago)",
                self.landings,
                self.age_min,
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeptMain {
    version: u32,
    looked_at: f64,
    projects: BTreeMap<String, KeptProject>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeptProject {
    rank: u8,
    state: String,
    head: String,
    first: String,
    more: Vec<String>,
    fact: Value,
    #[serde(default)]
    reds: Vec<KeptRed>,
    #[serde(default)]
    still: bool,
    #[serde(default)]
    not_tested: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeptRed {
    test: String,
    name: String,
    line: String,
}

/// What the watch holds of every project whose settings lie beside a log.
#[derive(Debug, Default)]
pub struct Stands {
    looked: Option<f64>,
    projects: BTreeMap<String, Follow>,
    /// By project: what its main's reds cost its other lanes (lane_reds.rs).
    lane_reds: BTreeMap<String, lane_reds::Of>,
    /// Settled `*.json` files in `_global/land` proven not to carry a `"project"` field, skipped without re-reading.
    non_project_json: HashMap<PathBuf, FileStamp>,
    /// Last live `fleet q main` reading loaded from disk on startup; cleared once the first live look completes.
    kept: Option<KeptMain>,
}

type StartsCache = (FileStamp, Result<Vec<String>, String>, Option<String>);

#[derive(Debug, Default)]
struct Follow {
    watch: WatchShown,
    trunk: String,
    /// What the way out owed, and when that was looked up.
    owes: (u64, Vec<String>),
    /// Why its settings or its log did not read at the last look.
    why: Option<String>,
    /// Why no engine could start there, and since when.
    refused: Option<(f64, String)>,
    lint_finding: Option<String>,
    lint_told_only: Option<String>,
    /// The pause between two whole rounds that its settings ask for: landings wait that long for one, and nothing stands still.
    pause_ms: u64,
    /// Settled `PROJECT.json` stamp -> `(log_path, trunk)` so unchanged ticks skip re-reading `PROJECT.json`.
    settings_cache: Option<(FileStamp, PathBuf, String)>,
    /// Settled `(PROJECT.json stamp, land.next.projects words)` -> cached `starts` refusal reason.
    starts_cache: Option<StartsCache>,
}

impl Follow {
    fn sync_log(&mut self, log: &Path, trunk: String, now_ms: u64, left_after_ms: Option<u64>) {
        // What it owes is read anew while it still owes anything: a sentence held for the ten minutes of OWES_MS outlives
        // what it says.
        let owes_due = self.owes.0 == 0 || !self.owes.1.is_empty() || now_ms.saturating_sub(self.owes.0) >= OWES_MS;
        match heads::show_watch(log, &mut self.watch, now_ms, owes_due, RED_LIES_MS, left_after_ms) {
            Ok(owes_update) => {
                self.trunk = trunk;
                if let Some((late, silent)) = owes_update {
                    self.owes = (now_ms, format_owes(late, silent, now_ms));
                }
                self.why = None;
            }
            Err(Fault(why)) => {
                self.why = Some(format!("RED: {why}"));
            }
        }
    }

    /// Of the last day, in whole minutes: red, neither red nor known, and covered by the log at all.
    fn day(&self, now: f64) -> [u64; 3] {
        let (end, day) = (ms(now), ms(now - DAY_S));
        let begin = self.watch.from.map_or(end, |from| from.max(day));
        self.window_minutes(begin, end, now)
    }

    /// Of one window [begin, end], in whole minutes: red, neither red nor known, and covered by the log at all.
    fn window_minutes(&self, begin: u64, end: u64, now: f64) -> [u64; 3] {
        let minutes = |mut spans: Vec<(u64, u64)>| {
            spans.sort_unstable();
            let (mut sum, mut at) = (0, begin);
            for (from, to) in spans {
                sum += to.min(end).saturating_sub(from.max(at));
                at = at.max(to);
            }
            sum / 60_000
        };
        let mut red = self.watch.reds.mended.iter().filter(|&&(from, _)| from < end).cloned()
            .collect::<Vec<_>>();
        red.extend(self.watch.reds.open.iter().map(|r| (r.since_ms, end)));
        let mut both = [red.clone(), self.watch.quiet.clone()].concat();
        if now - s(self.watch.to) > QUIET_S && end > self.watch.to {
            both.push((self.watch.to, end));
        }
        let red = minutes(red);
        [red, minutes(both) - red, end.saturating_sub(begin) / 60_000]
    }

    fn window_spells(&self, reds: &[OpenRed], check: Option<&(u64, String)>, begin: u64, end: u64) -> (u64, u64) {
        let mut spans: Vec<(u64, u64)> = self.watch.reds.mended.iter()
            .map(|&(from, to)| (from.max(begin), to.min(end)))
            .chain(reds.iter().map(|r| (r.since_ms.max(begin), end)))
            .chain(check.map_or_else(Vec::new, |(at_ms, _)| vec![((*at_ms).max(begin), end)]))
            .filter(|(from, to)| from < to)
            .collect();
        spans.sort_unstable();
        let (mut spells, mut over, mut cur) = (0u64, 0u64, None::<(u64, u64)>);
        for (from, to) in spans {
            match &mut cur {
                Some((_, open_to)) if from <= *open_to => *open_to = (*open_to).max(to),
                _ => {
                    if let Some((f0, t0)) = cur.take() {
                        spells += 1;
                        over += u64::from(t0 - f0 > 15 * 60_000);
                    }
                    cur = Some((from, to));
                }
            }
        }
        if let Some((f0, t0)) = cur.take() {
            spells += 1;
            over += u64::from(t0 - f0 > 15 * 60_000);
        }
        (spells, over)
    }

    fn window_bars(&self, reds: &[OpenRed], check: Option<&(u64, String)>, begin: u64, end: u64, now: f64, bars: &MainBars) -> String {
        // The replay begins at `from`; a window wholly before it was never read. A window that reaches into it
        // reads from its beginning, and the minutes before that are unknown, never covered.
        if self.watch.from.is_none_or(|from| from >= end) {
            return "unknown".to_owned();
        }
        let begin = begin.max(self.watch.from.unwrap_or(begin));
        let [red, unknown, covered] = self.window_minutes(begin, end, now);
        let mut greens: Vec<f64> = self.watch.reds.mended.iter()
            .filter(|&&(from, _)| from >= begin && from < end)
            .map(|&(from, to)| (to.saturating_sub(from)) as f64 / 60_000.0)
            .collect();
        greens.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let at = |q: f64| {
            let i = ((q * greens.len() as f64).ceil() as usize).clamp(1, greens.len());
            greens[i - 1]
        };
        let half = if greens.is_empty() { "unknown".to_owned() } else { format!("{:.0} min", at(0.5)) };
        let nine = if greens.is_empty() { "unknown".to_owned() } else { format!("{:.0} min", at(0.9)) };
        let no_red = if covered == 0 {
            "unknown".to_owned()
        } else {
            let free = covered.saturating_sub(red).saturating_sub(unknown);
            format!("{:.0}% (bar {:.0}%)", 100.0 * free as f64 / covered as f64, bars.no_red_pct)
        };
        let (_spells, over15) = self.window_spells(reds, check, begin, end);
        format!("half {half} (bar {:.0} min), nine-of-ten {nine} (bar {:.0} min), no-red {no_red}, spells over 15 min {over15} (bar {})",
            bars.half_min, bars.nine_min, bars.spells)
    }

    fn still(&self, now: f64) -> Vec<String> {
        let mut still = self.why.as_ref().map_or_else(|| self.watch.beats.lines(ms(now)), |why| vec![why.clone()]);
        // No fault by itself, but it can be why a part seems to stand still.
        if !still.is_empty() {
            still.extend(self.watch.strange.clone());
            still.splice(0..0, self.refused.iter().map(|(_, why)| why.clone()));
        }
        still
    }

    /// The engine that runs goes on with the settings it began with, and none could start after it: found by the next reboot
    /// if nobody says it now. A while is left to whoever changes the row and the settings one after the other.
    fn last_one(&self, now: f64) -> Option<String> {
        let (since, why) = self.refused.as_ref().filter(|(since, _)| self.still(now).is_empty() && now - since >= s(fleetd_land::watch::SILENT_MS))?;
        Some(format!("{why}. The one that runs goes on until it is stopped or this machine starts again, for {:.0} min now", (now - since) / 60.0))
    }

    /// What somebody has to be told of it: what stands still, and what its way out owes though it goes round.
    fn needs(&self, now: f64) -> Vec<String> {
        [self.still(now), self.last_one(now).into_iter().collect(), self.owes.1.clone()].concat()
    }

    fn head_short(&self) -> &str {
        self.watch.head_commit.as_ref().map_or_else(
            || self.watch.landed.last().map_or("a main where nothing has landed yet", |l| l.commit.as_str().get(..12).unwrap_or_default()),
            |c| c.as_str().get(..12).unwrap_or_default(),
        )
    }

    /// The landings that the last ended whole round has not seen: how many, and when the first of them landed.
    fn untested(&self) -> Option<(usize, u64)> {
        let lag = &self.watch.round_lag;
        if lag.own_tests || lag.landings == 0 {
            return None;
        }
        if let Some(stand) = self.watch.head_stand.as_ref() {
            if stand.tests > 0 && stand.red.is_empty() && stand.open.is_empty() {
                return None;
            }
        }
        Some((lag.landings, lag.first_untested_ms?))
    }

    fn not_tested(&self, now: f64, bar: NotTestedBar) -> Option<NotTested> {
        let (landings, first_untested_ms) = self.untested()?;
        let age_ms = ms(now).saturating_sub(first_untested_ms);
        // After a pause that was asked for, a round needs its own time too.
        let paused = if self.pause_ms == 0 { 0 } else { self.pause_ms + ms(NOT_TESTED_COUNT_AFTER_S) };
        let many = landings > bar.max_landings && age_ms > ms(NOT_TESTED_COUNT_AFTER_S).max(paused);
        if !many && age_ms <= ms(bar.max_age_s).max(paused) {
            return None;
        }
        Some(NotTested {
            since: self.watch.round_lag.since.clone(),
            landings,
            age_min: age_ms / 60_000,
            first_untested_ms,
        })
    }

    /// The rest of the green or not-tested line: how many of the head's listed tests have an answer that holds
    /// there, and how the last whole round of tests behind ended. "Green" is no test red; this says
    /// how much of the head is actually answered, so a head with half its answers never reads whole.
    fn round_said(&self, now: f64, allow_green: bool) -> String {
        let answered = match &self.watch.head_stand {
            Some(stand) => format!(", {} of {} have answered there", stand.tests - stand.red.len() - stand.open.len(), stand.tests),
            None => ", its tests are not listed yet".to_owned(),
        };
        let round = match &self.watch.round {
            Some((at, t, ended)) => {
                let outcome = if t.red > 0 {
                    format!("{} red", t.red)
                } else if t.due == 0 && t.late == 0 && t.unanswered == 0 && t.skipped == 0 {
                    if allow_green { "green".to_owned() } else { "all passed".to_owned() }
                } else {
                    let mut outcome = format!("{} of {} answered, {} due", ended.answered, ended.asked, t.due);
                    if t.skipped > 0 {
                        outcome.push_str(&format!(", {} skipped", t.skipped));
                    }
                    if t.unanswered > 0 {
                        outcome.push_str(&format!(", {} unanswered", t.unanswered));
                    }
                    if t.late > 0 {
                        outcome.push_str(&format!(", {} late", t.late));
                    }
                    outcome
                };
                let asked = format!("{} asked and {} answered", ended.asked, ended.answered);
                let counts = if t.carried > 0 {
                    format!("{asked}, {} carried over, {} in all", t.carried, ended.answered as u64 + t.carried)
                } else {
                    asked
                };
                format!("; whole round last ended at {} ({}): {counts}, {outcome}", t.head.as_str().get(..12).unwrap_or_default(), pt(*at, now))
            }
            None => "; no whole round has ended yet".to_owned(),
        };
        let wait = match self.watch.behind_wait.as_deref() {
            Some(did) => match fleetd_land::behind::wait_until(did) {
                Some(at_ms) => format!("; next round at the earliest {}, nothing is red", pt(at_ms, now)),
                None => format!("; {did}"),
            },
            None => String::new(),
        };
        format!("{answered}{round}{wait}")
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a clock's seconds")]
fn pt(at_ms: u64, now: f64) -> String {
    static ZONE: OnceLock<Zone> = OnceLock::new();
    let zone = ZONE.get_or_init(|| Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| Zone::utc()));
    let t = (at_ms / 1000) as i64;
    let abbr = zone.abbr_at(t);
    let word = match abbr.as_str() {
        "PST" | "PDT" | "MST" | "MDT" | "CST" | "CDT" | "EST" | "EDT" => format!("{}T", &abbr[..1]),
        _ => abbr,
    };
    format!("{} {word}", zone.day_clock(t, zone.date_at((ms(now) / 1000) as i64)))
}

/// Formats what the way out of a log owes from `(late, silent)` already computed inside `heads_cache`.
fn format_owes(mut owes: Vec<String>, silent: Vec<Silent>, now_ms: u64) -> Vec<String> {
    // Every part that owes something is told, never only the hunts: an enter nobody answered, landings that ran no test and a head
    // that no test was asked on stand still as much as a red without a hunt does.
    let mut parts: BTreeMap<&str, Vec<&Silent>> = BTreeMap::new();
    silent.iter().for_each(|s| parts.entry(s.part).or_default().push(s));
    for (part, left) in parts {
        let Some(oldest) = left.iter().min_by_key(|s| s.since_ms) else { continue };
        let min = now_ms.saturating_sub(oldest.since_ms) / 60_000;
        owes.push(match part {
            "take out" => format!("RED: {} reds of main have no hunt, the oldest for {min} min: {}", left.len(), oldest.why),
            _ => format!("RED: the part {part} owes and is silent for {min} min: {}", oldest.why),
        });
    }
    owes
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a clock's seconds")]
fn ms(at: f64) -> u64 {
    (at * 1000.0) as u64
}

#[allow(clippy::cast_precision_loss, reason = "milliseconds since 1970 fit")]
fn s(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// A reading of an incident: whether all is well, None when that is not known, and the words for it.
pub type Reading = (Option<bool>, String);

impl Stands {
    /// Every project the landing system stands for has its settings beside its log.
    #[cfg(test)]
    fn look(&mut self, fleet_home: &Path, now: f64) {
        self.look_with(fleet_home, now, None);
    }

    fn look_with(&mut self, fleet_home: &Path, now: f64, left_after_ms: Option<u64>) {
        let kept = std::fs::read_dir(fleet_home.join(fleetd_land::desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
        let projects_words: Result<Vec<String>, String> = crate::land::stand::projects_words(fleet_home).map_err(|Fault(why)| why);
        let projects_ref = projects_words.as_deref().map_err(String::as_str);
        let mut before = std::mem::take(&mut self.projects);
        let prev_non_project = std::mem::take(&mut self.non_project_json);
        let mut next_non_project = HashMap::new();
        let now_ms = ms(now);
        for path in kept.filter(|p| p.extension().is_some_and(|x| x == "json")) {
            let before_stamp = settled_file_at(&path, now);
            if let Some((st, true)) = before_stamp {
                if prev_non_project.get(&path) == Some(&st) {
                    next_non_project.insert(path, st);
                    continue;
                }
            }
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let mut follow = before.remove(&name).unwrap_or_default();
            let settled_stamp = before_stamp.and_then(|(st, settled)| settled.then_some(st));
            let cached_kept = settled_stamp.and_then(|st| {
                follow.settings_cache.as_ref().filter(|(cst, ..)| *cst == st).map(|(_, log, trunk)| (log.clone(), trunk.clone()))
            });
            let cached_starts = settled_stamp.and_then(|st| {
                follow.starts_cache.as_ref().filter(|(cst, cwords, _)| *cst == st && *cwords == projects_words).map(|(_, _, err)| err.clone())
            });
            let since = follow.refused.take().map_or(now, |(since, _)| since);
            if let Some((log, trunk)) = cached_kept {
                follow.sync_log(&log, trunk, now_ms, left_after_ms);
                let starts_err = match cached_starts {
                    Some(err) => err,
                    None => match std::fs::read(&path) { // fail-open-allow: unreadable settings are reported on follow.refused
                        Ok(bytes) => {
                            let err = crate::land::stand::starts_with(fleet_home, &name, &bytes, projects_ref).err().map(|Fault(why)| why);
                            if let Some(st) = settled_stamp.filter(|st| settled_file_at(&path, now).is_some_and(|(a, s)| s && a == *st)) {
                                follow.starts_cache = Some((st, projects_words.clone(), err.clone()));
                            }
                            err
                        }
                        Err(e) => Some(format!("{}: {e}", path.display())),
                    },
                };
                follow.refused = starts_err.map(|why| (since, format!("RED: no engine can start here: {why}")));
                self.projects.insert(name, follow);
                continue;
            }
            // Cold, changed, or inside the racy window: read PROJECT.json once and reuse the bytes for all checks.
            let raw = std::fs::read(&path); // fail-open-allow: one that does not read goes on to be named below
            let names = raw.as_deref().ok().and_then(|t| serde_json::from_slice::<Value>(t).ok()).is_none_or(|v| v.get("project").is_some());
            if !names {
                if let Some(st) = settled_stamp.filter(|st| settled_file_at(&path, now).is_some_and(|(a, s)| s && a == *st)) {
                    next_non_project.insert(path, st);
                }
                continue;
            }
            let after_settled = settled_stamp.filter(|st| settled_file_at(&path, now).is_some_and(|(a, s)| s && a == *st));
            match raw.as_deref().map_err(|e| Fault(format!("{}: {e}", path.display()))).and_then(|bytes| Kept::parse(&path, bytes)) {
                Ok(kept) => {
                    follow.settings_cache = after_settled.map(|st| (st, kept.log.clone(), kept.project.trunk.clone()));
                    follow.pause_ms = kept.engine.behind.apart_ms;
                    follow.sync_log(&kept.log, kept.project.trunk, now_ms, left_after_ms);
                }
                Err(Fault(why)) => match crate::land::stand::without_file(fleet_home, &name) {
                    Ok((log, trunk)) => {
                        follow.settings_cache = after_settled.map(|st| (st, log.clone(), trunk.clone()));
                        follow.sync_log(&log, trunk, now_ms, left_after_ms);
                    }
                    Err(_) => {
                        follow.settings_cache = None;
                        follow.why = Some(format!("RED: {why}"));
                    }
                },
            }
            let starts_err = match &raw {
                Ok(bytes) => {
                    let err = crate::land::stand::starts_with(fleet_home, &name, bytes, projects_ref).err().map(|Fault(why)| why);
                    follow.starts_cache = after_settled.map(|st| (st, projects_words.clone(), err.clone()));
                    err
                }
                Err(e) => {
                    follow.starts_cache = None;
                    Some(format!("{}: {e}", path.display()))
                }
            };
            follow.refused = starts_err.map(|why| (since, format!("RED: no engine can start here: {why}")));
            self.projects.insert(name, follow);
        }
        self.non_project_json = next_non_project;
        // One whose engine needs no file (or whose file omits "project") has its orders folder, with the engine's own word in it.
        let orders = std::fs::read_dir(fleet_home.join(fleetd_land::desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
        for path in orders.filter(|p| p.extension().is_some_and(|x| x == "orders")) {
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if self.projects.contains_key(&name) || !crate::land::stand::stood(fleet_home, &name) {
                continue;
            }
            let mut follow = before.remove(&name).unwrap_or_default();
            match crate::land::stand::without_file(fleet_home, &name) {
                Ok((log, trunk)) => {
                    follow.sync_log(&log, trunk, now_ms, left_after_ms);
                    follow.refused = None;
                }
                Err(Fault(why)) => follow.why = Some(format!("RED: no engine can start here: {why}")),
            }
            self.projects.insert(name, follow);
        }
        // One that has landed here before; the settings also name projects that never do in this home.
        for name in crate::land::stand::names_from(projects_words.as_deref().unwrap_or(&[])) {
            let path = fleet_home.join(fleetd_land::desk::DIR).join(format!("{name}.json"));
            if matches!(path.try_exists(), Ok(false)) && !crate::land::stand::stood(fleet_home, &name) && fleetd_land::desk::log_of(fleet_home, &name).exists() {
                let follow = Follow { why: Some(format!("RED: no engine can start here: {} is not there", path.display())), ..before.remove(&name).unwrap_or_default() };
                self.projects.insert(name, follow);
            }
        }
        self.looked = Some(now);
        self.kept = None;
    }

    fn kept_main_path(fleet_home: &Path) -> PathBuf {
        fleet_home.join(KEPT_MAIN)
    }

    /// Loads a previously persisted `fleet q main` reading from disk at startup.
    /// Missing, unreadable, oversized, or structurally invalid files leave `self.kept = None` (UNKNOWN).
    pub fn load_kept(&mut self, fleet_home: &Path) {
        let path = Self::kept_main_path(fleet_home);
        // fail-open-allow: a missing, unreadable, oversized, or corrupt kept reading falls back to UNKNOWN
        let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, KEPT_MAIN_MAX_BYTES, false) else {
            self.kept = None;
            return;
        };
        let Ok(doc) = serde_json::from_slice::<KeptMain>(&bytes) else {
            self.kept = None;
            return;
        };
        let valid = doc.version == KEPT_MAIN_VERSION
            && doc.looked_at.is_finite()
            && doc.looked_at > 0.0
            && !doc.projects.is_empty()
            && doc.projects.values().all(|p| {
                matches!(p.state.as_str(), "red" | "green" | "unknown" | "not_tested")
                    && !p.first.is_empty()
                    && p.fact.is_object()
            });
        self.kept = valid.then_some(doc);
    }

    /// Persists the current live `fleet q main` reading atomically so a restart serves it with its age
    /// until the first live look completes.
    fn save_kept(&self, fleet_home: &Path, now: f64, bar: NotTestedBar, bars: MainBars) {
        let Some(looked_at) = self.looked else { return };
        let path = Self::kept_main_path(fleet_home);
        if self.projects.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        let projects: BTreeMap<String, KeptProject> = self
            .projects
            .iter()
            .map(|(name, f)| (name.clone(), self.project_reading(name, f, now, bar, bars)))
            .collect();
        let snapshot = KeptMain { version: KEPT_MAIN_VERSION, looked_at, projects };
        let Ok(bytes) = serde_json::to_vec(&snapshot) else { return };
        if bytes.len() as u64 > KEPT_MAIN_MAX_BYTES {
            return;
        }
        if let Some(parent) = path.parent() {
            if let Err(why) = fleetd_infra::fs::create_private_dirs(parent) {
                eprintln!("{}: main reading dir not created: {why}", parent.display());
                return;
            }
        }
        if let Err(why) = fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
            eprintln!("{}: main reading not kept, the next start begins unread: {why}", path.display());
        }
    }

    /// Renders one project's live `fleet q main` reading, shared between live queries and snapshot persistence.
    fn project_reading(&self, name: &str, f: &Follow, now: f64, bar: NotTestedBar, bars: MainBars) -> KeptProject {
        // The head is the newest commit that landed, an undo's too: `lands` keeps no landing of
        // its own for one, and the answers said of it are of that commit.
        let head = f.head_short();
        let (still, mut reds) = (f.still(now), f.watch.reds.open.clone());
        reds.sort_by_key(|r| r.since_ms);
        let told = f.watch.red_lint.as_ref()
            .filter(|r| f.lint_told_only.as_ref() == Some(&r.newest_job))
            .and(f.lint_finding.as_ref());
        let check = f.watch.red_lint.as_ref().filter(|_| told.is_none()).map(|r| {
            let at = r.first.as_str().get(..12).unwrap_or_default();
            let now = r.newest_commit.as_str().get(..12).unwrap_or_default();
            let next = f.watch.beats.lints_next().map_or_else(String::new, |n| format!("; {n}"));
            (r.since_ms, format!("the check behind main is RED since {at}; newest answer: job {} at {now}{next}", r.newest_job))
        });
        let since = |at_ms: u64, project: &str| format!("main of {project} is RED since {} ({:.0} min)", clock_day_hm(Some(s(at_ms))), (now - s(at_ms)) / 60.0);
        // The older of the two: a test that turned red a minute ago makes no day-old red of the check young.
        let since_ms = reds.first().map(|r| r.since_ms).into_iter().chain(check.as_ref().map(|(at_ms, _)| *at_ms)).min();
        let not_tested = (since_ms.is_none() && still.is_empty()).then(|| f.not_tested(now, bar)).flatten();
        let state = if since_ms.is_some() {
            "red"
        } else if !still.is_empty() {
            "unknown"
        } else if not_tested.is_some() {
            "not_tested"
        } else {
            "green"
        };
        let mut fact = serde_json::json!({"project": name, "state": state, "since": since_ms.map(s), "tests": reds.len(), "check": check.is_some(),
            "detail": reds.iter().map(|r| r.test.to_string()).collect::<Vec<_>>()});
        if let Some(nt) = &not_tested {
            fact["not_tested_since"] = nt.since.as_ref().map(|c| c.as_str().get(..12).unwrap_or_default()).into();
            fact["not_tested_landings"] = nt.landings.into();
        }
        let cut = f.watch.round.as_ref().filter(|(_, _, ended)| ended.answered < ended.asked);
        if let Some((_, t, _)) = cut {
            fact["round_due_streak"] = f.watch.round_due_streak.max(1).into();
            fact["round_due"] = t.due.into();
        }
        let due_round = cut.map(|(_, _, ended)| {
            let n = f.watch.round_due_streak.max(1);
            format!("; the last {n} round(s) ended at their time limit, {} test(s) without an answer", ended.asked - ended.answered)
        });
        let first = match reds.first() {
            Some(red) => (0u8, format!("{}: {} test(s) of {name}, main at {head}{}", since(since_ms.unwrap_or(red.since_ms), name), reds.len(), due_round.as_deref().unwrap_or(""))),
            None if check.is_some() => check.as_ref().map(|(at_ms, said)| {
                let finding = f.lint_finding.as_ref().map_or_else(String::new, |w| format!("{w}: "));
                (0u8, format!("{}: {finding}{said}; no test of {name} is red; main at {head}", since(*at_ms, name)))
            }).unwrap_or_default(),
            None if !still.is_empty() => (1u8, format!("main of {name} is UNKNOWN at {head}: its landing system stands still, so nothing tests it")),
            None => match &not_tested {
                Some(nt) => (1u8, format!("{}: no test of {name} is red{}", nt.lead(name, head), f.round_said(now, false))),
                None => {
                    // A main in its usual round: green, with what that round has not seen and how old it is.
                    let behind = f.untested().filter(|_| f.watch.round.is_some()).map(|(n, first)| {
                        let noun = if n == 1 { "landing" } else { "landings" };
                        format!("; {n} {noun} since that round, the oldest {} min ago", ms(now).saturating_sub(first) / 60_000)
                    });
                    (2u8, format!("main of {name} is green at {head}: no listed test of it is red{}{}", f.round_said(now, true), behind.unwrap_or_default()))
                }
            },
        };
        let first = match told {
            Some(words) => {
                fact["told"] = words.clone().into();
                (first.0, format!("{}; only told: {words}", first.1))
            }
            None => first,
        };
        let [red, unknown, covered] = f.day(now);
        // Spells, not episodes: overlapping red spans of the last day (each test's mended and open
        // spans, and the red check behind main) join into one spell; a spell over 15 min is counted apart.
        let (end, begin) = (ms(now), f.watch.from.map_or(ms(now), |from| from.max(ms(now - DAY_S))));
        let (spells, over15) = f.window_spells(&reds, check.as_ref(), begin, end);
        let day = format!("over 24h: red {red} min in {spells} spell(s), {over15} of them over 15 min, unknown {unknown} min, covered {covered} of 1440 min; bars 24h: {}, prev 24h: {}",
            f.window_bars(&reds, check.as_ref(), begin, end, now, &bars),
            f.window_bars(&reds, check.as_ref(), ms(now - 2.0 * DAY_S), ms(now - DAY_S), now, &bars));
        let kept_reds: Vec<KeptRed> = reds
            .iter()
            .map(|r| KeptRed { test: r.test.to_string(), name: r.test.name().to_owned(), line: red_line(r, now) })
            .collect();
        let still_flag = !still.is_empty();
        // Beside red tests it has a line of its own.
        let check = check.filter(|_| !reds.is_empty()).map(|(_, said)| said);
        let more = still.into_iter().chain(kept_reds.iter().map(|r| r.line.clone())).chain(check).map(|l| format!("  {l}"));
        (fact["line"], fact["red_min"], fact["covered_min"], fact["spells"], fact["spells_over_15"]) =
            (first.1.clone().into(), red.into(), covered.into(), spells.into(), over15.into());
        let lanes = self.lane_reds.get(name).map(|of| lane_reds::said(of, ms(now)));
        let lanes = lanes.map(|(line, row)| {
            fact["lane_jobs"] = row;
            line
        });
        KeptProject {
            rank: first.0,
            state: state.to_owned(),
            head: head.to_owned(),
            first: first.1,
            more: lanes.into_iter().chain([day]).chain(more).collect(),
            fact,
            reds: kept_reds,
            still: still_flag,
            not_tested: not_tested.is_some(),
        }
    }

    /// Serves `fleet q main` from the pre-restart disk snapshot while `self.looked` is `None`.
    /// Returns `None` when the snapshot is too old or invalid, falling back to `main UNKNOWN`.
    fn kept_main_lines(kept: &KeptMain, args: &[String], now: f64) -> Option<Result<Vec<String>, String>> {
        let age_s = now - kept.looked_at;
        if !age_s.is_finite() || age_s > KEPT_MAIN_MAX_AGE_S || kept.looked_at > now + KEPT_MAIN_MAX_FUTURE_S {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "bounded to 0..=KEPT_MAIN_MAX_AGE_S")]
        let age_min = (age_s.max(0.0) / 60.0).round() as u64;
        let age_note = format!("read {age_min} min ago, before the last start");
        let json = args.iter().any(|a| a == "--json");
        let (mut parsed, mut words) = (Vec::new(), args.iter().filter(|a| *a != "--json"));
        let here = || kept.projects.keys().cloned().collect::<Vec<_>>().join(", ");
        while let Some(word) = words.next() {
            match word.as_str() {
                "--project" => match words.next() {
                    None => return Some(Err(format!("--project takes a name; the ones here are {}", here()))),
                    Some(name) if kept.projects.contains_key(name) => parsed.push(name),
                    Some(name) => return Some(Err(format!("no landing system of {name} stands here; the ones here are {}", here()))),
                },
                option if option.starts_with("--") => return Some(Err(format!("no option {option}; fleet q main [PROJECT...] [TEST...] [--json]"))),
                _ => parsed.push(word),
            }
        }
        let (named, tests): (Vec<&String>, Vec<&String>) = parsed.iter().copied().partition(|a| kept.projects.contains_key(*a));
        let among = || kept.projects.iter().filter(|(name, _)| named.is_empty() || named.contains(name));
        let mut said = Vec::new();
        for (_, p) in among().filter(|_| tests.is_empty()) {
            // Never read a pre-restart green snapshot as "green now": past tense + age on the lead line,
            // and JSON state `"stale_green"` so no naive JSON reader mistakes it for live green.
            let aged_first = if p.state == "green" {
                format!("{} ({age_note})", p.first.replacen(" is green ", " was green ", 1))
            } else {
                format!("{} ({age_note})", p.first)
            };
            let mut fact = p.fact.clone();
            fact["line"] = aged_first.clone().into();
            fact["stale"] = json!(true);
            fact["read_at"] = json!(kept.looked_at);
            fact["read_age_min"] = json!(age_min);
            fact["age_note"] = age_note.clone().into();
            if p.state == "green" {
                fact["state"] = json!("stale_green");
                fact["last_state"] = json!("green");
            }
            said.push(((p.rank, aged_first), p.more.clone(), fact));
        }
        if said.is_empty() {
            if parsed.is_empty() {
                if json {
                    return Some(Ok(vec!["[]".into()]));
                }
                return Some(Err("main UNKNOWN: no landing system stands here for that".into()));
            }
            let words: Vec<&str> = tests.iter().map(|a| a.as_str()).collect();
            let mut hits = Vec::new();
            for (name, p) in among() {
                for r in &p.reds {
                    if words.iter().any(|w| r.test.contains(*w) || r.name.contains(*w)) {
                        hits.push(format!("{name}: {} ({age_note})", r.line));
                    }
                }
            }
            if hits.is_empty() {
                let where_at = |p: &KeptProject| {
                    if p.still {
                        format!("UNKNOWN at {}: the landing system stands still", p.head)
                    } else if p.not_tested {
                        format!("NOT TESTED at {}: no test has answered its landings", p.head)
                    } else {
                        format!("at {}", p.head)
                    }
                };
                let where_at = match among().collect::<Vec<_>>().as_slice() {
                    [] => "a main where nothing has landed yet".to_owned(),
                    [(_, p)] => format!("main {}", where_at(p)),
                    many => many.iter().map(|(name, p)| format!("{name} {}", where_at(p))).collect::<Vec<_>>().join(", "),
                };
                return Some(Err(format!("no open red matches {}, {where_at} ({age_note})", words.join(" "))));
            }
            if json {
                return Some(Ok(vec![Value::Array(hits.into_iter().map(Value::String).collect()).to_string()]));
            }
            return Some(Ok(hits));
        }
        said.sort_by_key(|((rank, _), ..)| *rank);
        if json {
            return Some(Ok(vec![Value::Array(said.into_iter().map(|(.., fact)| fact).collect()).to_string()]));
        }
        Some(Ok(said.into_iter().flat_map(|((_, first), more, _)| std::iter::once(first).chain(more)).collect()))
    }

    /// What this watch says of itself: nothing it holds counts when it does not look.
    fn asleep(&self, now: f64) -> Option<String> {
        match self.looked {
            None => Some("the watch over the landing systems has not looked yet".into()),
            Some(at) if now - at > LOOK_S => Some(format!("the watch over the landing systems has not looked for {:.0} min", (now - at) / 60.0)),
            Some(_) => None,
        }
    }

    /// The incident `land-still`.
    pub fn still(&self, now: f64) -> Reading {
        if let Some(why) = self.asleep(now) {
            return (self.looked.map(|_| false), why);
        }
        let lines: Vec<String> = self
            .projects
            .iter()
            .flat_map(|(name, f)| f.still(now).into_iter().chain(f.owes.1.iter().cloned()).map(move |l| format!("{name}: {l}")))
            .collect();
        match (lines.is_empty(), self.projects.len()) {
            (true, 0) => (None, "no landing system stands on this machine".into()),
            (true, n) => (Some(true), format!("every part of {n} landing system(s) goes round")),
            (false, _) => (Some(false), lines.join("; ")),
        }
    }

    /// The incident `main-red`: a test that is red on main for `after_min` minutes, whatever became of its hunt.
    pub fn main_red(&self, now: f64, after_min: f64) -> Reading {
        if let Some(why) = self.asleep(now) {
            return (None, why);
        }
        if self.projects.is_empty() {
            return (None, "no landing system stands on this machine".into());
        }
        let mut old = Vec::new();
        for (name, f) in &self.projects {
            old.extend(f.watch.reds.open.iter().filter(|r| now - s(r.since_ms) >= after_min * 60.0).map(|r| format!("{name}: {}", red_line(r, now))));
        }
        if old.is_empty() {
            return (Some(true), format!("no test is red on main for {after_min:.0} min"));
        }
        (Some(false), format!("nobody mended {} red test(s) of main: {}", old.len(), old.join("; ")))
    }

    /// `fleet q main [PROJECT] [--json]`: the worst project first. `--json` says the same facts as one array, one
    /// object a project, for a reader that draws them (the console's /landed and Home).
    #[cfg(test)]
    fn main_lines(&self, args: &[String], now: f64) -> Result<Vec<String>, String> {
        self.main_lines_with(args, now, NotTestedBar::default(), MainBars::default())
    }

    pub fn main_lines_with(&self, args: &[String], now: f64, bar: NotTestedBar, bars: MainBars) -> Result<Vec<String>, String> {
        if let Some(why) = self.asleep(now) {
            if self.looked.is_none() {
                if let Some(kept) = &self.kept {
                    if let Some(out) = Self::kept_main_lines(kept, args, now) {
                        return out;
                    }
                }
            }
            return Err(format!("main UNKNOWN: {why}"));
        }
        let json = args.iter().any(|a| a == "--json");
        let (mut args, mut words) = (Vec::new(), args.iter().filter(|a| *a != "--json"));
        while let Some(word) = words.next() {
            // An option it does not have is refused: looked for as a test's name it reads "no open red matches".
            match word.as_str() {
                "--project" => args.push(self.named_project(words.next())?),
                option if option.starts_with("--") => return Err(format!("no option {option}; fleet q main [PROJECT...] [TEST...] [--json]")),
                _ => args.push(word),
            }
        }
        // Beside a project's name every other word is a test to look for in that project, never dropped.
        let (named, tests): (Vec<&String>, Vec<&String>) = args.iter().copied().partition(|a| self.projects.contains_key(*a));
        let among = || self.projects.iter().filter(|(name, _)| named.is_empty() || named.contains(name));
        let mut said = Vec::new();
        for (name, f) in among().filter(|_| tests.is_empty()) {
            let reading = self.project_reading(name, f, now, bar, bars);
            said.push(((reading.rank, reading.first), reading.more, reading.fact));
        }
        // A word that is no project is looked for in the names of the open reds of the projects left (contains);
        // each found one is its red line. None found: "no open red matches WORD, main at HEAD", which is true for a
        // typo as well, so it must not say "not red": the watch holds no list of test names.
        if said.is_empty() {
            if args.is_empty() {
                // No landing system, or none of that name: an empty array in JSON, never a red test's line.
                if json {
                    return Ok(vec!["[]".into()]);
                }
                return Err("main UNKNOWN: no landing system stands here for that".into());
            }
            let words = tests.iter().map(|a| a.as_str()).collect::<Vec<_>>();
            let mut hits = Vec::new();
            for (name, f) in among() {
                for r in f.watch.reds.open.iter() {
                    let test = r.test.to_string();
                    if words.iter().any(|w| test.contains(*w) || r.test.name().contains(*w)) {
                        hits.push(format!("{name}: {}", red_line(r, now)));
                    }
                }
            }
            if hits.is_empty() {
                let where_at = |f: &Follow| {
                    let head = f.watch.head_commit.as_ref().map_or_else(
                        || f.watch.landed.last().map_or("a main where nothing has landed yet".to_owned(), |l| l.commit.as_str().get(..12).unwrap_or_default().to_owned()),
                        |c| c.as_str().get(..12).unwrap_or_default().to_owned(),
                    );
                    if !f.still(now).is_empty() {
                        format!("UNKNOWN at {head}: the landing system stands still")
                    } else if f.not_tested(now, bar).is_some() {
                        format!("NOT TESTED at {head}: no test has answered its landings")
                    } else {
                        format!("at {head}")
                    }
                };
                let where_at = match among().collect::<Vec<_>>().as_slice() {
                    [] => "a main where nothing has landed yet".to_owned(),
                    [(_, f)] => format!("main {}", where_at(f)),
                    many => many.iter().map(|(name, f)| format!("{name} {}", where_at(f))).collect::<Vec<_>>().join(", "),
                };
                return Err(format!("no open red matches {}, {where_at}", words.join(" ")));
            }
            if json {
                return Ok(vec![Value::Array(hits.into_iter().map(Value::String).collect()).to_string()]);
            }
            return Ok(hits);
        }
        said.sort_by_key(|((rank, _), ..)| *rank);
        if json {
            return Ok(vec![Value::Array(said.into_iter().map(|(.., fact)| fact).collect()).to_string()]);
        }
        Ok(said.into_iter().flat_map(|((_, first), more, _)| std::iter::once(first).chain(more)).collect())
    }

    /// The project a word names. One that is none here is told which ones are, never an empty list that reads as no lands.
    fn named_project<'a>(&self, word: Option<&'a String>) -> Result<&'a String, String> {
        let here = || self.projects.keys().cloned().collect::<Vec<_>>().join(", ");
        let word = word.ok_or_else(|| format!("--project takes a name; the ones here are {}", here()))?;
        if self.projects.contains_key(word) { Ok(word) } else { Err(format!("no landing system of {word} stands here; the ones here are {}", here())) }
    }

    /// `fleet q lands [PROJECT] [--hours H] [--project P|--all] [--json]`.
    fn lands(&self, args: &[String], now: f64) -> Result<Vec<String>, String> {
        let (mut hours, mut only, mut words) = (24.0, None, args.iter());
        while let Some(word) = words.next() {
            match word.as_str() {
                "--json" => {}
                "--all" => only = None,
                "--hours" => hours = words.next().and_then(|h| h.parse::<f64>().ok()).filter(|h| *h > 0.0 && h.is_finite()).ok_or("--hours takes a number above 0")?,
                "--project" => only = Some(self.named_project(words.next())?),
                option if option.starts_with("--") => return Err(format!("no option {option}; fleet q lands [PROJECT] [--hours H] [--all] [--json]")),
                // As in `fleet q main PROJECT`. Dropped, it gave every project's count for the one asked of.
                _ => only = Some(self.named_project(Some(word))?),
            }
        }
        let asleep = self.asleep(now);
        let from = now - hours * DAY_S / 24.0;
        let (mut took, mut mended) = (Vec::new(), Vec::new());
        let (mut open, mut judged, mut landed, mut pushed, mut out) = (0, 0, 0, 0, 0);
        let mut rows = Vec::new();
        for (name, f) in self.projects.iter().filter(|(name, _)| only.is_none_or(|p| p == *name)) {
            for l in &f.watch.landed {
                let (at, asked, reader_min) = (
                    s(l.at_ms),
                    l.asked.as_ref().map(|(_, a)| (s(l.at_ms) - s(*a) - s(l.reader_ms)).max(0.0) / 60.0),
                    (l.reader_ms > 0).then(|| s(l.reader_ms) / 60.0),
                );
                let in_window = at >= from;
                let out_in = l.out.is_some() && s(l.out_at_ms) >= from;
                if !in_window && !out_in {
                    continue;
                }
                if in_window {
                    landed += 1;
                    judged += usize::from(f.watch.reds.judged.contains(&l.commit));
                    pushed += usize::from(asked.is_none());
                    took.extend(asked);
                }
                out += usize::from(out_in);
                rows.push((l.at_ms, json!({"project": name, "at": at, "commit": l.commit, "change": l.change, "author": l.author, "took_min": asked, "reader_min": reader_min, "out": l.out})));
            }
            open += f.watch.reds.open.len();
            mended.extend(f.watch.reds.mended.iter().filter(|(_, to)| s(*to) >= from).map(|(since, to)| (s(*to) - s(*since)).max(0.0) / 60.0));
        }
        took.sort_by(f64::total_cmp);
        mended.sort_by(f64::total_cmp);
        rows.sort_by_key(|(at, _)| *at);
        if args.iter().any(|a| a == "--json") {
            let doc = json!({"hours": hours, "unread_why": asleep, "landed": landed, "pushed_past": pushed, "taken_out": out,
                "land_call_to_main": {"samples": took.len(), "p50_min": pct(&took, 0.5), "p90_min": pct(&took, 0.9)},
                "recovery": {"status": if asleep.is_none() { "ok" } else { "unread" }, "completed_episodes": mended.len(), "open_episodes": open,
                    "judged_lands": judged, "p50_min": pct(&mended, 0.5), "p90_min": pct(&mended, 0.9)},
                "rows": rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>()});
            return Ok(vec![doc.to_string()]);
        }
        if let Some(why) = asleep {
            return Err(format!("lands UNKNOWN: {why}"));
        }
        let say = |of: &[f64]| pct(of, 0.5).zip(pct(of, 0.9)).map_or_else(|| "none".to_owned(), |(a, b)| format!("half within {a:.1} min, nine of ten within {b:.1} min"));
        let mut lines = vec![
            format!("{landed} landed in {hours} h ({pushed} pushed past the landing system), {out} taken out in that time; {judged} with a test's answer"),
            format!("from ask to main: {}", say(&took)),
            format!("from a red test to its cure: {}; {open} red now", say(&mended)),
        ];
        let blind = self.projects.iter().filter(|(name, f)| only.is_none_or(|p| p == *name) && !f.still(now).is_empty());
        lines.extend(blind.map(|(name, _)| format!("UNKNOWN whether anybody pushed past the landing system of {name}: it stands still, see fleet q main {name}")));
        let kept = |(_, r): &(u64, Value)| !r["out"].is_null();
        let shown: Vec<&Value> = rows.iter().rev().take(20).map(|(_, r)| r)
            .chain(rows.iter().rev().skip(20).filter(|r| kept(r)).map(|(_, r)| r)).collect();
        if rows.len() > 20 {
            let left_out = rows.iter().rev().skip(20).filter(|r| kept(r)).count();
            let rest = if left_out > 0 { format!(", and the {left_out} of the rest that went out in the window") } else { String::new() };
            lines.push(format!("newest 20 of {}, --json for all{rest}", rows.len()));
        }
        lines.extend(shown.into_iter().map(|r| {
            let word = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
            let held = r["reader_min"].as_f64().map_or_else(String::new, |m| format!(", reader wait {m:.1} min"));
            // The project's name in front of the line: one list carries all projects, and a reader who cannot
            // tell whose change it is looking at attributes work to the wrong project (the JSON row's "project").
            format!("  {} {} {} {} by {}{}{}", word("project"), clock_day_hm(Some(r["at"].as_f64().unwrap_or_default())), word("commit").get(..12).unwrap_or_default(), word("change"), word("author"), held,
                if r["out"].is_null() { "" } else { ", out again" })
        }));
        Ok(lines)
    }

    /// The tests that were red and green on one head, for the loose threads.
    pub fn flaked(&self) -> Vec<fleetd_bones::threads::Flaked> {
        let of = self.projects.values().flat_map(|f| &f.watch.reds.shaky);
        of.map(|(test, commit, at)| fleetd_bones::threads::Flaked { test: test.to_string(), sha: commit.to_string(), at: s(*at) }).collect()
    }

    /// What was handed in and has no answer yet, for `fleet q waits`.
    pub fn waits(&self, now: f64) -> Result<Vec<Value>, String> {
        self.asleep(now).map_or_else(|| {
            Ok(self.projects.values().flat_map(|f| &f.watch.waits).map(|(branch, at)| json!({"lane": branch, "state": "handed in", "age_s": now - s(*at)})).collect())
        }, Err)
    }
}

fn red_line(r: &OpenRed, now: f64) -> String {
    // The newest are the likeliest; one that was never green has all of main before it.
    let newest = &r.suspects[r.suspects.len().saturating_sub(12)..];
    let mut suspects: Vec<&str> = newest.iter().map(|c| c.0.as_str()).collect();
    let more = (r.suspects.len() > newest.len()).then(|| format!("({} older)", r.suspects.len() - newest.len()));
    suspects.extend(more.as_deref());
    let kept = r.kept_by.as_ref().map_or_else(String::new, |why| format!(": {why}"));
    format!("RED {} for {:.0} min, first at {} in job {}: {}{kept}; landed since its last green: {}", r.test, (now - s(r.since_ms)) / 60.0,
        r.first_red.as_str().get(..12).unwrap_or_default(), r.job, hunted(r.ended.map(|(end, _)| end), r.guilty.is_some(), r.kept_by.as_deref()), suspects.join(" "))
}

/// The job: it looks, and tells the seat of the landing what needs a person, once an hour for each project.
pub(super) struct Watch {
    held: Held,
    pub(super) binds: Binds,
    pub(super) conf: Conf,
    pub(super) room: Option<Arc<dyn RoomPost>>,
    told: HashMap<String, u64>,
    /// By project: per-red-stretch findings already told, asked lanes, and cached job parses.
    lints: HashMap<String, ProjectLints>,
    /// What the job of a red check printed. None: it did not read.
    log_of: JobLog,
    /// First-parent git blame `(commit_oid, line_text)` starting at `(file, line)` of a checked commit.
    blame_of: BlameOf,
    /// How many looks in a row the front could not sign, and the hour in which that was last told.
    unsigned: (u32, Option<u64>),
    /// By the commit of a refused change that nobody took up again: when its author was told. None: nothing more is owed.
    left: HashMap<Oid, Option<u64>>,
    /// Per `(project, metric)`: consecutive looks over 1.5x of its 7-day baseline and whether this episode was told.
    slow: HashMap<(String, SpeedMetric), SlowState>,
    not_tested: HashMap<String, String>,
    parts_incomplete: HashMap<String, u64>,
    lane_reds: HashMap<String, lane_reds::LaneReds>,
    /// The forges that did not answer about a request (requests.rs).
    pub(super) requests: requests::Slower,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SpeedMetric {
    AskP50,
    AskP90,
    RoundMin,
    RedToOut,
}

impl SpeedMetric {
    const ALL: [Self; 4] = [Self::AskP50, Self::AskP90, Self::RoundMin, Self::RedToOut];

    fn label(self) -> &'static str {
        match self {
            Self::AskP50 => "ask to main middle",
            Self::AskP90 => "ask to main nine of ten",
            Self::RoundMin => "minutes of a round",
            Self::RedToOut => "first red to out",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::AskP50 => "ask50",
            Self::AskP90 => "ask90",
            Self::RoundMin => "round",
            Self::RedToOut => "out",
        }
    }
}

#[derive(Debug, Default)]
struct SlowState {
    streak: u32,
    told: bool,
    /// The ms from which this metric has been continuously well since it was last told; None when it is not, or has
    /// not been told yet. A told spell is retold only after this has run a whole hour (fault 1).
    well_since: Option<u64>,
    /// The fixed start ms of the spell this state told, held so a later spell of the same metrics gets its own key
    /// (the chat refuses a written key with new words, so a shared key would silence every later slowdown).
    spell_start: Option<u64>,
}

struct SlowHit {
    recent: f64,
    week: f64,
    since_ms: u64,
    end_ms: u64,
}

fn check_speed_metric(samples: &[(u64, f64, u64)], recent_n: usize, q: f64, now_ms: u64) -> Option<SlowHit> {
    let week: Vec<(u64, f64, u64)> = samples
        .iter()
        .copied()
        .filter(|(at, _, _)| *at <= now_ms && now_ms.saturating_sub(*at) <= WEEK_MS)
        .collect();
    if week.len() <= recent_n {
        return None;
    }
    let recent = &week[week.len() - recent_n..];
    let week_vals: Vec<f64> = week.iter().map(|(_, v, _)| *v).collect();
    let recent_vals: Vec<f64> = recent.iter().map(|(_, v, _)| *v).collect();
    let week_val = pct(&week_vals, q)?;
    let recent_val = pct(&recent_vals, q)?;
    let bar = (week_val * SLOW_FACTOR).max(week_val + SLOW_LEAST_MIN);
    if week_val <= 0.0 || recent_val <= bar {
        return None;
    }
    let since_ms = recent.iter().find(|(_, v, _)| *v > bar).map_or(recent[0].0, |(at, _, _)| *at);
    let end_ms = recent.last().map_or(now_ms, |(at, _, _)| *at);
    Some(SlowHit { recent: recent_val, week: week_val, since_ms, end_ms })
}

/// The middle of the recent rounds' test time beside the middle of the week's, as a ratio. None when it did not read (no round
/// told it, or the week's middle is not positive). Within [`WORK_TOLERANCE`] of 1 the tests took as long as ever. Above it
/// they took longer by their own clocks: more work, a slower box, or more of them side by side.
fn round_work_ratio(rounds: &[(u64, f64, u64)], recent_n: usize, now_ms: u64) -> Option<f64> {
    let week: Vec<(u64, f64, u64)> = rounds
        .iter()
        .copied()
        .filter(|(at, _, _)| *at <= now_ms && now_ms.saturating_sub(*at) <= WEEK_MS && *at != 0)
        .filter(|(_, _, core)| *core > 0)
        .collect();
    if week.len() <= recent_n {
        return None;
    }
    let recent = &week[week.len() - recent_n..];
    let week_mid = pct(&week.iter().map(|(_, _, c)| *c as f64).collect::<Vec<f64>>(), 0.5)?;
    let recent_mid = pct(&recent.iter().map(|(_, _, c)| *c as f64).collect::<Vec<f64>>(), 0.5)?;
    (week_mid > 0.0).then(|| recent_mid / week_mid)
}

/// How far the middle of a round's test time may sit from the week's middle and still be read as the same.
const WORK_TOLERANCE: f64 = 0.25;

#[derive(Debug, Default)]
struct ProjectLints {
    first: String,
    /// `(intro_commit, finding_key)` already notified during this red stretch.
    told: HashSet<(String, String)>,
    /// `(intro_commit, check_name)` -> max reported count notified for truncated `FAIL <check>` blocks.
    told_truncated: HashMap<(String, String), usize>,
    /// `(change_id, finding_key)` already asked during this red stretch, so no lane is asked twice for one finding.
    asked_lanes: HashSet<(String, String)>,
    /// Cached parsed findings per fab job id, so each job log is fetched at most once.
    jobs: HashMap<String, Option<ParsedFindings>>,
}

impl ProjectLints {
    fn for_stretch(first: String) -> Self {
        Self { first, ..Self::default() }
    }

    fn already_told(&self, intro: &str, finding: &LintFinding) -> bool {
        match &finding.kind {
            FindingKind::Truncated { check, count } => self
                .told_truncated
                .get(&(intro.to_owned(), check.clone()))
                .is_some_and(|prev| *prev >= *count),
            FindingKind::Exact { check } => {
                self.told.contains(&(intro.to_owned(), finding.key.clone()))
                    || check
                        .as_deref()
                        .is_some_and(|c| self.told_truncated.contains_key(&(intro.to_owned(), c.to_owned())))
            }
        }
    }

    fn record_told(&mut self, intro: &str, finding: &LintFinding, lanes: &[(fleetd_land::kinds::ChangeId, String)]) {
        match &finding.kind {
            FindingKind::Truncated { check, count } => {
                self.told_truncated
                    .entry((intro.to_owned(), check.clone()))
                    .and_modify(|prev| *prev = (*prev).max(*count))
                    .or_insert(*count);
            }
            FindingKind::Exact { .. } => {
                self.told.insert((intro.to_owned(), finding.key.clone()));
            }
        }
        for (change, _) in lanes {
            self.asked_lanes.insert((change.0.clone(), finding.key.clone()));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FindingKind {
    Exact { check: Option<String> },
    Truncated { check: String, count: usize },
}

#[derive(Debug, Clone)]
struct LintFinding {
    key: String,
    kind: FindingKind,
    display: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct ParsedFindings {
    findings: Vec<LintFinding>,
    exact_keys: HashSet<String>,
    truncated_checks: HashMap<String, usize>,
    /// Every finding is a `TOLD` line and no other piece of the check ended red.
    told_only: bool,
}

impl ParsedFindings {
    fn holds(&self, finding: &LintFinding) -> bool {
        match &finding.kind {
            FindingKind::Truncated { check, count } => {
                self.truncated_checks.get(check).is_some_and(|prev| *prev >= *count)
            }
            FindingKind::Exact { check } => {
                self.exact_keys.contains(&finding.key)
                    || check.as_deref().is_some_and(|c| self.truncated_checks.contains_key(c))
            }
        }
    }
}

const LEAD_FINDING_NAMES: usize = 3;
const MAX_LEAD_CHARS: usize = 120;

fn clip_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Extracts a short finding token (`NAME`, `NAME file:line`, or `file:line`) from one diagnostic
/// line, cutting before any brace/control char and raw message text, capped at `MAX_LEAD_CHARS`.
fn trim_finding_name(raw: &str) -> String {
    let head = raw.split(['{', '}', '\n', '\r', '\t']).next().unwrap_or("").trim();
    let mut parts = head.split_whitespace();
    let Some(first) = parts.next() else {
        return String::new();
    };
    let first_clean = first.trim_end_matches([':', ',', ';']);
    if first_clean.is_empty() {
        return String::new();
    }
    if !first.contains([':', '/']) {
        if let Some(raw_second) = parts.next() {
            let second = raw_second.trim_end_matches([':', ',', ';']);
            if !second.is_empty() && (first_clean == "FAIL" || second.contains([':', '/', '.'])) {
                return clip_chars(&format!("{first_clean} {second}"), MAX_LEAD_CHARS);
            }
        }
    }
    clip_chars(first_clean, MAX_LEAD_CHARS)
}

fn finding_name(f: &LintFinding) -> String {
    if f.key == "unreadable" {
        return "unreadable".to_owned();
    }
    if let Some(name) = f.key.strip_prefix("part:") {
        return name.to_owned();
    }
    if f.key == "nopiece" {
        return String::new();
    }
    if let Some(line) = f.display.iter().find(|l| !l.starts_with("FAIL ")) {
        let name = trim_finding_name(line);
        if !name.is_empty() {
            return name;
        }
    }
    if let Some(header) = f.display.first() {
        let name = trim_finding_name(header);
        if !name.is_empty() {
            return name;
        }
    }
    let fallback = trim_finding_name(f.key.strip_prefix("line:").or_else(|| f.key.strip_prefix("fail:")).unwrap_or(&f.key));
    if fallback.is_empty() { "lint-finding".to_owned() } else { fallback }
}

/// A rule name: an all-caps token with a letter, as fleet's lint codes stand (`STORE_UNDECLARED`, `CUSTOM_JSON`).
fn rule_token(w: &str) -> bool {
    let tok = w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '\'' | '"' | ',' | ';' | ':'));
    tok.len() > 1
        && tok.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && tok.chars().any(|c| c.is_ascii_uppercase())
}

/// True when a finding's own lines name something: a source `FILE:LINE` (or the compiler's `-->`), a rule name (`STORE_UNDECLARED`, `CUSTOM_JSON`), or a test name (`m::it_holds`).
fn names_a_finding(f: &LintFinding) -> bool {
    if f.key == "unreadable" {
        return true;
    }
    if f.key == "nopiece" || f.key.starts_with("part:") {
        return true;
    }
    f.display.iter().filter(|l| !l.starts_with("FAIL ")).any(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        words.first().is_some_and(|w| *w == "-->")
            || words.iter().any(|w| {
                fleetd_land::lints::named_file(w).is_some_and(|(_, line)| line.is_some()) || w.contains("::") || rule_token(w)
            })
    })
}

/// First distinct finding names for a one-line notice or `fleet q main` lead, bounded to at most
/// `LEAD_FINDING_NAMES` items and strictly `<= MAX_LEAD_CHARS` characters overall.
fn lead_finding_names(findings: &[LintFinding]) -> String {
    let mut unique: Vec<String> = Vec::new();
    for f in findings {
        let name = finding_name(f);
        if !name.is_empty() && !unique.contains(&name) {
            unique.push(name);
        }
    }
    if unique.is_empty() {
        return String::new();
    }
    let total = unique.len();
    for k in (1..=total.min(LEAD_FINDING_NAMES)).rev() {
        let head = unique[..k].join("; ");
        let extra = total - k;
        let out = if extra > 0 { format!("{head} (+{extra} more)") } else { head };
        if out.chars().count() <= MAX_LEAD_CHARS {
            return out;
        }
    }
    let extra = total - 1;
    let suffix = if extra > 0 { format!(" (+{extra} more)") } else { String::new() };
    let budget = MAX_LEAD_CHARS.saturating_sub(suffix.chars().count());
    format!("{}{suffix}", clip_chars(&unique[0], budget))
}

/// Normalizes a single diagnostic line so line/column/row-number shifts or catalog-wording tweaks do not look like a new finding.
fn normalize_finding_line(line: &str) -> String {
    let trimmed = line.split(": no production source under ").next().unwrap_or(line);
    let trimmed = trimmed.split(BROUGHT_BY).next().unwrap_or(trimmed);
    // Nor is the commit it was read at, another one in every run: with it each check made every open red a new one.
    let trimmed = trimmed.split(" [ran at ").next().unwrap_or(trimmed);
    let no_pos = trimmed
        .split(':')
        .filter(|f| !f.chars().all(|c| c.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join(":");
    let mut words = Vec::new();
    let mut prev_row = false;
    for w in no_pos.split_whitespace() {
        if prev_row && w.trim_end_matches(':').chars().all(|c| c.is_ascii_digit()) {
            if w.ends_with(':') {
                if let Some(last) = words.last_mut() {
                    *last = format!("{last}:");
                }
            }
            prev_row = false;
            continue;
        }
        prev_row = w == "row";
        if w.chars().any(|c| c.is_ascii_digit()) && !w.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        words.push(w.to_owned());
    }
    words.join(" ")
}

#[derive(Debug, Clone, Copy, Default)]
struct LintSummary {
    front_ok: bool,
    clippy_ok: bool,
    warnings: usize,
    checks_ok: bool,
    mac_ok: bool,
}

fn is_lint_summary(line: &str) -> bool {
    line.starts_with("front-starts-once ") && line.contains(", checks/run ")
}

fn parse_lint_summary(line: &str) -> Option<LintSummary> {
    if !is_lint_summary(line) {
        return None;
    }
    let mut s = LintSummary { clippy_ok: true, mac_ok: true, ..LintSummary::default() };
    for part in line.split(',').map(str::trim) {
        if let Some(v) = part.strip_prefix("front-starts-once ") {
            s.front_ok = v == "0";
        } else if let Some(v) = part.strip_prefix("clippy ") {
            s.clippy_ok = v == "0";
        } else if let Some(v) = part.strip_suffix(" warnings") {
            s.warnings = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = part.strip_prefix("checks/run ") {
            s.checks_ok = v == "0";
        } else if let Some(v) = part.strip_prefix("mac ") {
            s.mac_ok = v == "0";
        }
    }
    Some(s)
}

fn is_compiler_warning(line: &str) -> bool {
    line.contains(": warning:") || line.trim_start().starts_with("warning:")
}

fn is_warning_sum(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("warning:") else { return false };
    let mut words = rest.split_whitespace();
    // The crate stands first (`fleetd-chat`, or `fleetd-chat (lib)`); the sum ends with the count it printed.
    words.next().is_some_and(|head| !head.starts_with('(')) && words.any(|w| w.starts_with("generated"))
}

fn finding_place(line: &str) -> bool {
    line.split_whitespace().any(|w| {
        w == "-->" || fleetd_land::lints::named_file(w).is_some_and(|(_, n)| n.is_some())
    })
}

fn warning_words(line: &str) -> Option<String> {
    if let Some((_, msg)) = line.split_once(": warning:") {
        Some(normalize_finding_line(msg))
    } else {
        line.trim_start().strip_prefix("warning:").map(normalize_finding_line)
    }
}

fn is_lint_noise(line: &str) -> bool {
    let t = line.trim();
    t.is_empty()
        || line.starts_with("fabd-node: ")
        || line.starts_with("fab: ")
        || t.strip_prefix("DEAD_PARTS").is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        || (t.starts_with("{\"count\":") && t.contains("\"head\":"))
        || line.starts_with("stage-fleetd: no ")
        || line.starts_with("stage-fleetd: artifact-manifest.json names commit ")
        || line.starts_with("front-starts-once: the front started and answered in ")
        || line.starts_with("mac-check-gate: PASS")
        || t.starts_with("Compiling ")
        || t.starts_with("Checking ")
        || t.starts_with("Finished ")
        || t.starts_with("Blocking ")
        || t.starts_with("Updating ")
        || t.starts_with("Downloading ")
}

fn parse_reported_count(rest: &str) -> Option<usize> {
    let mut parts = rest.split_whitespace();
    let count = parts.next()?.parse::<usize>().ok()?;
    parts.next().filter(|w| w.starts_with("finding(s)"))?;
    Some(count)
}

/// Parses a lint job log into distinct normalized findings, filtering per-commit telemetry/progress noise.
/// The status lines of a leg log, each as `(piece, ended_code, line)`: `LEG fmt ended 1 after 9 s`
/// and `py-sync rc=0 start=... end=...`. A piece stands in this list only by its OWN line's code,
/// so a `rc=0` line never reads as red. A log without such lines is not a leg log and keeps the
/// old tail-of-log reading.
fn leg_statuses(raw: &[&str]) -> Vec<(String, u32, String)> {
    let mut out = Vec::new();
    for line in raw {
        if let Some(rest) = line.strip_prefix("LEG ") {
            let mut it = rest.split_whitespace();
            let Some(name) = it.next() else { continue };
            if it.next() == Some("ended") {
                if let Some(code) = it.next().and_then(|c| c.parse::<u32>().ok()) {
                    out.push((name.to_owned(), code, (*line).to_owned()));
                }
            }
            continue;
        }
        let mut it = line.split_whitespace();
        let Some(name) = it.next() else { continue };
        if let Some(code) = it.next().and_then(|w| w.strip_prefix("rc=")).and_then(|c| c.parse::<u32>().ok()) {
            out.push((name.to_owned(), code, (*line).to_owned()));
        }
    }
    out
}

fn parse_findings(log: &str) -> ParsedFindings {
    let raw: Vec<&str> = log.lines().collect();
    let mut out = ParsedFindings::default();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let summary = raw.iter().rev().find_map(|line| parse_lint_summary(line));

    // 1) Structured `FAIL <check>:` blocks from `checks/run`.
    let mut i = 0;
    while i < raw.len() {
        let line = raw[i];
        let Some((check_raw, rest)) = line.strip_prefix("FAIL ").and_then(|s| s.split_once(':')) else {
            i += 1;
            continue;
        };
        let check = check_raw.trim();
        let reported = parse_reported_count(rest);
        let mut items = Vec::new();
        i += 1;
        while i < raw.len() && raw[i].starts_with("  ") {
            let item = raw[i];
            let body = item.trim_start();
            if !body.is_empty() && !body.starts_with("remedy ") && !body.starts_with("WARN ") {
                items.push(item);
            }
            i += 1;
        }
        if let Some(n) = reported.filter(|n| !items.is_empty() && items.len() < *n) {
            let key = format!("fail:{check}:truncated");
            out.truncated_checks.entry(check.to_owned()).and_modify(|prev| *prev = (*prev).max(n)).or_insert(n);
            if seen_keys.insert(key.clone()) {
                let mut display = vec![line.to_owned()];
                display.extend(items.iter().take(TOLD_LINES.saturating_sub(1)).map(|s| (*s).to_owned()));
                out.findings.push(LintFinding { key, kind: FindingKind::Truncated { check: check.to_owned(), count: n }, display });
            }
            continue;
        }
        if items.is_empty() {
            let key = format!("fail:{check}:{}", normalize_finding_line(rest));
            out.exact_keys.insert(key.clone());
            if seen_keys.insert(key.clone()) {
                out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: Some(check.to_owned()) }, display: vec![line.to_owned()] });
            }
            continue;
        }
        let mut need_header = true;
        for item in items {
            let key = format!("fail:{check}:{}", normalize_finding_line(item));
            out.exact_keys.insert(key.clone());
            if seen_keys.insert(key.clone()) {
                let display = if std::mem::take(&mut need_header) { vec![line.to_owned(), item.to_owned()] } else { vec![item.to_owned()] };
                out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: Some(check.to_owned()) }, display });
            }
        }
    }
    if !out.findings.is_empty() {
        // Only the summary says that the pieces printing no `FAIL` block passed too.
        out.told_only = summary.is_some_and(|s| s.front_ok && s.clippy_ok && s.checks_ok && s.mac_ok)
            && out.findings.iter().all(|f| {
                // A bare `FAIL` header with nothing under it says of no rule that it only tells.
                let mut said = f.display.iter().filter(|l| !l.starts_with("FAIL ")).peekable();
                said.peek().is_some() && said.all(|l| l.trim_start().starts_with("TOLD "))
            });
        return out;
    }

    // The leg log names its pieces by their own status lines. A piece is named only when its own line says it ended
    // other than 0 (`LEG x ended 1`, `x rc=1`, `clippy 1`); a log whose every status line reads 0 names no piece, and
    // the pieces that passed are never named.
    let statuses = leg_statuses(&raw);
    if !statuses.is_empty() {
        let mut red: Vec<(String, String)> = statuses.into_iter().filter(|(_, code, _)| *code != 0).map(|(name, _, line)| (name, line)).collect();
        // A leg log that also carries the lint summary names its red summary pieces too.
        if let Some(s) = summary {
            for (name, ok) in [
                ("front-starts-once", s.front_ok),
                ("clippy", s.clippy_ok),
                ("checks/run", s.checks_ok),
                ("mac", s.mac_ok),
            ] {
                if !ok {
                    red.push((name.to_owned(), String::new()));
                }
            }
        }
        if red.is_empty() {
            out.findings.push(LintFinding { key: "nopiece".into(), kind: FindingKind::Exact { check: None }, display: vec!["(every piece's own line says it ended 0)".into()] });
        } else {
            for (name, line) in red {
                let key = format!("part:{name}");
                out.exact_keys.insert(key.clone());
                if seen_keys.insert(key.clone()) {
                    out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: None }, display: vec![line] });
                }
            }
        }
        return out;
    }

    let diag: Vec<&str> = raw
        .iter()
        .copied()
        .filter(|l| !is_lint_noise(l) && !is_lint_summary(l) && !l.starts_with("exit status ") && !is_warning_sum(l))
        .collect();
    let warnings_only = summary.is_some_and(|s| s.front_ok && s.clippy_ok && s.checks_ok && s.mac_ok && s.warnings > 0);
    let warning_lines: Vec<&str> = diag.iter().copied().filter(|l| is_compiler_warning(l)).collect();
    let (kept, from_front): (Vec<&str>, bool) = if warnings_only && !warning_lines.is_empty() {
        (warning_lines, true)
    } else if summary.is_some_and(|s| s.clippy_ok && !(s.checks_ok && s.warnings > 0))
        && diag.iter().any(|l| !is_compiler_warning(l))
    {
        (diag.into_iter().filter(|l| !is_compiler_warning(l)).collect(), false)
    } else if diag.is_empty() {
        (raw.iter().copied().filter(|l| !is_lint_noise(l) && !is_warning_sum(l)).collect(), false)
    } else {
        let all_warnings = !diag.is_empty() && diag.iter().all(|l| is_compiler_warning(l));
        (diag, all_warnings)
    };
    let chosen: &[&str] = if from_front {
        &kept
    } else {
        &kept[kept.len().saturating_sub(TOLD_LINES)..]
    };
    let same_words_placed = |line: &str| {
        let Some(words) = warning_words(line) else { return false };
        chosen.iter().any(|l| !std::ptr::eq(*l, line) && finding_place(l) && warning_words(l).is_some_and(|w| w == words))
    };
    let chosen: Vec<&str> = chosen
        .iter()
        .copied()
        .filter(|l| !is_compiler_warning(l) || finding_place(l) || !same_words_placed(l))
        .collect();
    for line in chosen {
        let key = format!("line:{}", normalize_finding_line(line));
        out.exact_keys.insert(key.clone());
        if seen_keys.insert(key.clone()) {
            out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: None }, display: vec![line.to_owned()] });
        }
    }
    out
}

type JobLog = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

fn job_log(from: &Path) -> JobLog {
    let from = from.to_path_buf();
    Arc::new(move |job| super::fab_cli(&from, &["job", "log", job]))
}

type BlamedLines = Vec<(String, String)>;
type BlameOf = Arc<dyn Fn(&str, &str, &str, usize) -> Option<BlamedLines> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum BlameTarget {
    /// Blame resolved the finding's `FILE:LINE` to specific landing(s) in the window.
    Blamed(Vec<(fleetd_land::kinds::ChangeId, String)>),
    Touched(String, Vec<(fleetd_land::kinds::ChangeId, String)>),
    /// No `FILE:LINE`, unreadable store/blame, or the line did not change since the last clean check.
    Window,
}

/// Extracts `(raw_path, line)` from a finding's diagnostic text when it names a source `FILE:LINE` (or `FILE:LINE:COL`).
fn finding_file_line(finding: &LintFinding) -> Option<(String, usize)> {
    if finding.key == "unreadable" || matches!(finding.kind, FindingKind::Truncated { .. }) {
        return None;
    }
    for line in finding.display.iter().filter(|l| !l.starts_with("FAIL ")) {
        if let Some((path, Some(line_no))) = line.split_whitespace().filter_map(fleetd_land::lints::named_file).find(|(_, n)| n.is_some()) {
            return Some((path.to_owned(), line_no));
        }
    }
    None
}

/// The source path a finding's diagnostic text names, whether it says a line or not (`FILE`, `FILE:LINE`, `FILE:LINE:COL`).
fn finding_named_path(finding: &LintFinding) -> Option<String> {
    if finding.key == "unreadable" || matches!(finding.kind, FindingKind::Truncated { .. }) {
        return None;
    }
    for line in finding.display.iter().filter(|l| !l.starts_with("FAIL ")) {
        let named: Vec<_> = line.split_whitespace().filter_map(fleetd_land::lints::named_file).collect();
        if let Some((path, _)) = named.iter().find(|(_, n)| n.is_some()).or_else(|| named.first()) {
            return Some((*path).to_owned());
        }
    }
    None
}

/// Whether a landing's touched path `p` is the file a finding names: it IS that path, or it ends with `/` and that path (the finding may name `lanefill.rs` while the landing touched `rust/crates/x/src/lanefill.rs`).
fn path_matches(p: &str, named: &str) -> bool {
    p == named || p.ends_with(&format!("/{named}"))
}

/// How `scripts/land-tests` ends a `TOLD` line whose red it can lay to one landing: these words, 40 hex or `HEAD`, `)`.
const BROUGHT_BY: &str = " (brought by ";

/// The commit a finding's own `TOLD` line names as the one that brought it. `HEAD` is the commit the check was asked of: its job
/// runs on a stand-in of that commit, whose id nobody else knows.
fn brought_by<'a>(finding: &'a LintFinding, asked: &'a str) -> Option<&'a str> {
    finding.display.iter().filter(|l| l.trim_start().starts_with("TOLD ")).find_map(|line| {
        let commit = line.rsplit_once(BROUGHT_BY)?.1.strip_suffix(')')?;
        match commit {
            "HEAD" => Some(asked),
            _ => (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())).then_some(commit),
        }
    })
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            return line[..i].trim();
        }
        i += 1;
    }
    line.trim()
}

fn paren_bracket_depth(lines: &[(String, String)]) -> i32 {
    let mut depth = 0i32;
    for (_, raw) in lines {
        let bytes = strip_line_comment(raw).as_bytes();
        let mut in_str = false;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if in_str {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if b == b'"' {
                in_str = true;
                i += 1;
                continue;
            }
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'') {
                    i += 4;
                    continue;
                }
                if bytes.get(i + 2) == Some(&b'\'') {
                    i += 3;
                    continue;
                }
            }
            if b == b'(' || b == b'[' {
                depth += 1;
            } else if b == b')' || b == b']' {
                depth -= 1;
            }
            i += 1;
        }
    }
    depth
}

/// Whether the expression/statement started at `so_far[0]` continues onto `rest[0]` (e.g. Rust method chains
/// where clippy points at the expression start line while a later `.map_or_else(...)` line changed).
fn continues_statement(so_far: &[(String, String)], rest: &[(String, String)]) -> bool {
    if rest.is_empty() {
        return false;
    }
    if paren_bracket_depth(so_far) > 0 {
        return true;
    }
    let Some(last) = so_far.iter().rev().map(|(_, l)| strip_line_comment(l)).find(|l| !l.is_empty()) else {
        return false;
    };
    if last.ends_with(';') || last.ends_with('{') || last.ends_with('}') {
        return false;
    }
    if rest[0].1.trim().is_empty() {
        return false;
    }
    let Some(next) = rest.iter().take_while(|(_, l)| !l.trim().is_empty()).map(|(_, l)| strip_line_comment(l)).find(|l| !l.is_empty()) else {
        return false;
    };
    if next.starts_with('}') {
        return false;
    }
    let next_cont = next.starts_with('.')
        || next.starts_with('?')
        || next.starts_with("&&")
        || next.starts_with("||")
        || next.starts_with("->")
        || next.starts_with("=>")
        || next.starts_with("::")
        || next.starts_with("+ ")
        || next.starts_with("* ")
        || next.starts_with("/ ")
        || next.starts_with("==")
        || next.starts_with("!=")
        || next.starts_with("<=")
        || next.starts_with(">=")
        || next.starts_with("where ");
    let last_cont = last.ends_with('\\')
        || last.ends_with('.')
        || last.ends_with("::")
        || last.ends_with("->")
        || last.ends_with("=>")
        || last.ends_with('=')
        || last.ends_with("&&")
        || last.ends_with("||")
        || last.ends_with('+')
        || last.ends_with('*')
        || last.ends_with('/')
        || last.ends_with('&')
        || last.ends_with('|');
    next_cont || last_cont
}

/// Maps first-parent blamed lines starting at the finding's `line` to landing(s) inside `window`.
/// Exact line `lines[0]` wins immediately; if it predates the window, continuation lines of the same
/// multi-line expression/statement are checked. Returns `None` when nothing in the statement changed in `window`.
fn blamed_window_lanes(
    window: &[(fleetd_land::kinds::ChangeId, String, Oid, Vec<String>)],
    lines: &[(String, String)],
) -> Option<Vec<(fleetd_land::kinds::ChangeId, String)>> {
    let first = lines.first()?;
    let by_commit: HashMap<&str, (&fleetd_land::kinds::ChangeId, &str)> = window
        .iter()
        .map(|(change, author, commit, _)| (commit.as_str(), (change, author.as_str())))
        .collect();
    if let Some((change, author)) = by_commit.get(first.0.as_str()) {
        return Some(vec![((*change).clone(), (*author).to_owned())]);
    }
    let mut matched: Vec<(fleetd_land::kinds::ChangeId, String)> = Vec::new();
    let mut i = 0;
    while i + 1 < lines.len() && continues_statement(&lines[..=i], &lines[i + 1..]) {
        if let Some((change, author)) = by_commit.get(lines[i + 1].0.as_str()) {
            if !matched.iter().any(|(c, _)| c == *change) {
                matched.push(((*change).clone(), (*author).to_owned()));
            }
        }
        i += 1;
    }
    (!matched.is_empty()).then_some(matched)
}

pub(super) fn git_in_store(store: &Path, args: &[&str], input: Option<&[u8]>) -> Option<Vec<u8>> {
    #[cfg(test)]
    if args.first() == Some(&"ls-tree") {
        if let Some(commit) = args.last() {
            LS_TREE_READS.lock().unwrap().push((store.to_path_buf(), commit.to_string()));
        }
    }
    let mut cmd = std::process::Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE"] {
        cmd.env_remove(name);
    }
    cmd.arg("--git-dir").arg(store).args(args);
    // fail-open-allow: an unreadable or slow store falls back to asking all window lanes
    let out = fleetd_infra::child::bounded(&mut cmd, input, BLAME_LIMIT).ok()?;
    out.status.is_some_and(|s| s.success()).then_some(out.out)
}


/// The `ls-tree -r --name-only` listing of each commit already read, per store: a path that misses `cat-file
/// --batch-check` shares its commit's one listing instead of walking the whole tree again. A commit's tree is
/// immutable, so an entry never stales; only the newest few of each store are kept.
type StoreTrees = HashMap<PathBuf, HashMap<String, Arc<HashSet<String>>>>;
/// Tree listings kept per store: a red stretch blames its newest commit and a handful beside it.
const STORE_TREE_COMMITS: usize = 8;

fn resolve_path_in_store(trees: &Mutex<StoreTrees>, store: &Path, commit: &str, raw_path: &str) -> Option<String> {
    let rust_path = format!("rust/{raw_path}");
    let query = format!("{commit}:{raw_path}\n{commit}:{rust_path}\n");
    if let Some(out) = git_in_store(store, &["cat-file", "--batch-check=%(objecttype)"], Some(query.as_bytes())) {
        let mut lines = String::from_utf8_lossy(&out).lines().map(str::to_owned).collect::<Vec<_>>().into_iter();
        if lines.next().as_deref() == Some("blob") {
            return Some(raw_path.to_owned());
        }
        if lines.next().as_deref() == Some("blob") {
            return Some(rust_path);
        }
    }
    let listed = {
        let mut all = hold(trees);
        let per_store = all.entry(store.to_path_buf()).or_default();
        match per_store.get(commit) {
            Some(hit) => Arc::clone(hit),
            None => {
                let tree = git_in_store(store, &["ls-tree", "-r", "--name-only", commit], None)?;
                let paths: HashSet<String> = String::from_utf8_lossy(&tree).lines().map(str::to_owned).collect();
                if per_store.len() >= STORE_TREE_COMMITS {
                    per_store.clear();
                }
                let hit = Arc::new(paths);
                per_store.insert(commit.to_owned(), Arc::clone(&hit));
                hit
            }
        }
    };
    let suffix = format!("/{raw_path}");
    let mut found: Option<String> = None;
    for path in listed.iter() {
        if path.as_str() == raw_path || path.ends_with(suffix.as_str()) {
            if found.is_some() {
                return None;
            }
            found = Some(path.clone());
        }
    }
    found
}

fn parse_blame_porcelain(out: &[u8], start_line: usize) -> Option<Vec<(String, String)>> {
    let text = String::from_utf8_lossy(out);
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(code) = line.strip_prefix('\t') {
            let oid = current.take()?;
            entries.push((oid, code.strip_suffix('\r').unwrap_or(code).to_owned()));
            continue;
        }
        if current.is_some() {
            continue;
        }
        let mut words = line.split_whitespace();
        let oid = words.next()?;
        let _orig = words.next()?;
        let final_line = words.next()?.parse::<usize>().ok()?;
        if oid.len() != 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if final_line != start_line + entries.len() {
            return None;
        }
        current = Some(oid.to_owned());
    }
    (!entries.is_empty()).then_some(entries)
}

fn blame_in_store(fleet_home: &Path) -> BlameOf {
    let fleet_home = fleet_home.to_path_buf();
    let trees: Arc<Mutex<StoreTrees>> = Arc::new(Mutex::new(HashMap::new()));
    Arc::new(move |project, commit, raw_path, line| {
        let store = fleetd_land::desk::store_of(&fleet_home, project).join(".git");
        if !store.exists() {
            return None;
        }
        let path = resolve_path_in_store(&trees, &store, commit, raw_path)?;
        let range = format!("{line},+{BLAME_SPAN}");
        let out = git_in_store(&store, &["blame", "--first-parent", "--porcelain", "-L", &range, commit, "--", &path], None)?;
        parse_blame_porcelain(&out, line)
    })
}

/// The refused changes of one project that nobody took up again, each with when it was refused.
struct Left {
    project: String,
    trunk: String,
    changes: Vec<(u64, Change, Refusal)>,
}

/// The lints hold no landing, so each new red finding is told once to the lanes landed after the last check without it.
struct RedLints {
    project: String,
    first: String,
    /// The NEWEST failed answer's job and commit: where the red stands now.
    job: String,
    newest: String,
    /// Failed heads in this red stretch, oldest to newest, each with what landed since the prior answered head.
    runs: Vec<fleetd_land::lints::RedRun>,
    /// How many failed answers this red rests on: 1 is one box so far, and a second one is being asked.
    failed: u32,
}

impl RedLints {
    fn of(project: &str, red: &Option<fleetd_land::lints::RedOwned>) -> Option<Self> {
        let red = red.as_ref()?;
        Some(Self {
            project: project.to_owned(),
            first: red.first.to_string(),
            job: red.newest_job.clone(),
            newest: red.newest_commit.to_string(),
            runs: red.runs.clone(),
            failed: red.failed,
        })
    }
}

impl Watch {
    pub(super) fn new(held: &Held, binds: &Binds, conf: &Conf, room: Option<Arc<dyn RoomPost>>) -> Self {
        {
            let mut stands = hold(held);
            if stands.looked.is_none() {
                stands.load_kept(&binds.fleet_home);
            }
        }
        Self { held: Arc::clone(held), binds: binds.clone(), conf: conf.clone(), room, told: HashMap::new(), lints: HashMap::new(), log_of: job_log(&binds.fleet_home), blame_of: blame_in_store(&binds.fleet_home), unsigned: (0, None), left: HashMap::new(), slow: HashMap::new(), not_tested: HashMap::new(), parts_incomplete: HashMap::new(), lane_reds: Default::default(), requests: HashMap::new() }
    }

    /// One project's look a round, the one longest due: fab and git are asked outside the lock, so nobody who asks of main
    /// waits for them, and no round waits for every project's. A project that cannot be read is said so on its own line.
    fn look_lane_reds(&mut self, now_ms: u64) {
        let home = &self.binds.fleet_home;
        let watched: Vec<String> = hold(&self.held).projects.keys().cloned().collect();
        let Some(name) = watched.into_iter().find(|name| self.lane_reds.entry(name.clone()).or_default().due(now_ms)) else { return };
        let checkout = crate::projects::all(&home.join("_global"))
            .and_then(|all| all.into_iter().find(|p| p.name == name).map(|p| p.checkout).ok_or_else(|| "no registered checkout bears its name".to_owned()));
        let found = hold(&self.held).projects.get(&name).map(|f| (f.why.is_none() && f.watch.from.is_some(), f.watch.reds.over.clone(), f.watch.reds.open.clone(), f.watch.landed.clone()));
        let Some((read, over, open, landed)) = found else { return };
        let looker = self.lane_reds.entry(name.clone()).or_default();
        let said = match checkout {
            // A log that did not read holds no red, which would count as none.
            _ if !read => Err("the landing log did not answer".into()),
            Ok(repo) => looker.look(home, &name, &repo, now_ms, &over, &open, &landed),
            Err(why) => Err(why),
        };
        looker.looked(now_ms);
        let bar = lane_reds::bar(&self.binds.fab_home, &name);
        let mut held = hold(&self.held);
        // One look without an answer leaves the last count, which says itself unknown once it is an hour old.
        if said.is_ok() || !matches!(held.lane_reds.get(&name), Some((Ok(_), _))) {
            held.lane_reds.insert(name, (said, bar));
        }
    }

    pub(super) fn round(&mut self, now: f64) -> Result<(), String> {
        let conf = self.conf.now();
        let after_ms = ms(conf.left_after_s);
        let bar = conf.not_tested_bar();
        let (needs, lints, left, past, speed, parts, not_tested) = fleetd_bones::clock::note_spent("stands_look", || {
            let mut held = hold(&self.held);
            held.look_with(&self.binds.fleet_home, now, Some(after_ms));
            let needs: Vec<_> = held.projects.iter().map(|(name, f)| (name.clone(), f.needs(now))).collect();
            let lints = held.projects.iter().filter_map(|(name, f)| RedLints::of(name, &f.watch.red_lint)).collect();
            let left = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| {
                Left { project: name.clone(), trunk: f.trunk.clone(), changes: f.watch.left.clone() }
            }).collect();
            let past: Vec<_> = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| (name.clone(), f.watch.past.clone())).collect();
            let speed: Vec<_> = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| (name.clone(), f.watch.speed.clone())).collect();
            let parts: Vec<_> = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| (name.clone(), f.watch.round_parts_incomplete.clone())).collect();
            let not_tested: Vec<_> = held
                .projects
                .iter()
                .filter(|(_, f)| f.why.is_none() && f.still(now).is_empty())
                .map(|(name, f)| {
                    let head = f.head_short();
                    let due = f.not_tested(now, bar).map(|nt| (nt.spell_key(), nt.lead(name, head)));
                    (name.clone(), due)
                })
                .collect();
            (needs, lints, left, past, speed, parts, not_tested)
        });
        fleetd_bones::clock::note_spent("lane_reds", || self.look_lane_reds(ms(now)));
        let front = needs.is_empty() || fleetd_bones::clock::note_spent("tell_front", || self.tell_front(ms(now) / 3_600_000));
        let front = if front { Ok(()) } else { Err("nobody was told that the front can not sign".to_owned()) };
        // Each is told, whatever became of the one before it; each tell's reads are named on the pass record.
        let all = [front,
            fleetd_bones::clock::note_spent("tell_needs", || self.tell(needs, now)),
            fleetd_bones::clock::note_spent("tell_lints", || self.tell_lints(lints)),
            fleetd_bones::clock::note_spent("tell_left", || self.tell_left(left, ms(now), after_ms)),
            fleetd_bones::clock::note_spent("tell_past", || self.tell_past(&past, ms(now))),
            fleetd_bones::clock::note_spent("tell_speed", || self.tell_speed(speed, now)),
            fleetd_bones::clock::note_spent("tell_parts_incomplete", || self.tell_parts_incomplete(parts, now)),
            fleetd_bones::clock::note_spent("tell_not_tested", || self.tell_not_tested(not_tested)),
            fleetd_bones::clock::note_spent("look_requests", || self.look_requests(ms(now))),
        ];
        hold(&self.held).save_kept(&self.binds.fleet_home, now, bar, conf.bars());
        let failed: Vec<String> = all.into_iter().filter_map(Result::err).collect();
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }

    /// Who hears that a landing system stands still: its keeper, whatever project it lands; else the trunk keeper's seat.
    fn landing_seat(&self) -> String {
        fleetd_tasks::keeper_of(&self.binds.fleet_home.join("_global"), None, &[concat!("rust/", file!())])
            .or_else(|| super::escalation(&self.binds.fab_home)).unwrap_or_default()
    }

    /// One key signs for every project, so this is told once. A single look can fall into a change of the key.
    fn tell_front(&mut self, hour: u64) -> bool {
        let Some(why) = self.binds.seal.as_ref().and_then(|seal| crate::land::stand::cannot_sign(&self.binds.fleet_home, &**seal)) else {
            self.unsigned.0 = 0;
            return true;
        };
        self.unsigned.0 += 1;
        if self.unsigned.0 < 2 || self.unsigned.1 == Some(hour) {
            return true;
        }
        let seat = self.landing_seat();
        let text = format!("[ACT] @{seat} RED: the front can not sign, so no enter, read or undo of a seat reaches a landing engine: {why}");
        // A row to a seat is signed with the same key, so where that fails this goes the way that needs none.
        let told = !seat.is_empty() && (self.binds.tell)(&seat, &text, &format!("land-front-unsigned/{hour}")).is_ok() || (self.binds.push)(&text);
        if told {
            self.unsigned.1 = Some(hour);
        }
        told
    }

    /// A refusal goes to its author.
    fn given_up(&mut self, changes: &mut Vec<(u64, Change, Refusal)>, now_ms: u64) {
        let of = |c: &Change| (branch_of(&c.id).to_owned(), c.tip.to_string());
        let common = || crate::land::shared::common_gitdir(&super::resolve(&self.conf.now(), &self.binds).ok()?.repo);
        let Some(common) = (!changes.is_empty()).then(common).flatten() else { return };
        let mut rows: BTreeMap<(&str, &str), i64> = BTreeMap::new();
        for (_, c, _) in changes.iter() {
            let asked = i64::try_from(c.asked_at_ms / 1000).unwrap_or(i64::MAX);
            rows.entry((branch_of(&c.id), c.tip.as_str())).and_modify(|at| *at = asked.min(*at)).or_insert(asked);
        }
        let seats: BTreeSet<&str> = changes.iter().map(|(_, c, _)| seat_of(&c.author)).filter(|seat| !seat.is_empty()).collect();
        let state = self.binds.fleet_home.join("_global");
        let of_seat = |seat| fleetd_tasks::retire::superseded_tips(&state, &common, seat, &rows, s(now_ms));
        let gone: BTreeSet<_> = seats.into_iter().flat_map(of_seat).map(|(lane, tip, _)| (lane, tip)).collect();
        changes.retain(|(_, c, _)| !gone.contains(&of(c)));
    }

    /// A lane whose name cites task rows that are ALL ended (done or abandoned) is passed over: its author gave up on them long ago, so ringing him for the change nobody will land again is a wrong alarm.
    fn row_ended(tasks: &fleetd_tasks::Tasks, ids: &[String]) -> bool {
        // Every row named must be ended: one open row beside an ended one is work still owed, and must ring. A row that
        // cannot be read is not ended, so a lane naming it rings.
        ids.iter().all(|id| tasks.row_strict(id).ok().flatten().is_some_and(|row| fleetd_tasks::record::closed(&row)))
    }

    fn tell_left(&mut self, left: Vec<Left>, now_ms: u64, after_ms: u64) -> Result<(), String> {
        let lead = self.landing_seat();
        let state = self.binds.fleet_home.join("_global");
        let mut tasks: Option<fleetd_tasks::Tasks> = None;
        let mut failed = Vec::new();
        for Left { project, trunk, mut changes } in left {
            changes.retain(|(_, c, _)| match self.left.get(&c.tip) {
                None => true,
                Some(told) => told.is_some_and(|at| now_ms.saturating_sub(at) >= after_ms),
            });
            self.given_up(&mut changes, now_ms);
            // A lane of a closed row entered on purpose with `--because` is work the author asked for: it rings as today.
            // A lane passed over is NOT entered in `self.left` the way one on the trunk is: `self.left` is never pruned, so
            // a `None` there would drop the tip for the life of this process, and `fab task reopen` on the row would then
            // never ring for a change that still lies. Judging it again is cheap now that the record is opened once.
            changes.retain(|(_, c, _)| {
                if c.because.is_some() {
                    return true;
                }
                let ids = crate::land::handed_in::task_ids_from_lane(branch_of(&c.id));
                if ids.is_empty() {
                    return true;
                }
                let tasks = tasks.get_or_insert_with(|| fleetd_tasks::Tasks::open(&state));
                !Self::row_ended(tasks, &ids)
            });
            if changes.is_empty() {
                continue;
            }
            // Settings that do not read name nobody: the door itself still refuses a reason it may not take.
            let kept = crate::land::stand::kept(&self.binds.fleet_home, &project).ok();
            let store = fleetd_land::desk::store_of(&self.binds.fleet_home, &project).join(".git");
            let tips: Vec<&Oid> = changes.iter().map(|(_, c, _)| &c.tip).collect();
            let done = fleetd_land::watch::done_on(&store, &format!("refs/remotes/origin/{trunk}"), &tips);
            // By the seat that asked, and whether it was told already.
            let mut rows: BTreeMap<(&str, bool), Vec<(&Oid, String)>> = BTreeMap::new();
            for (at, c, why) in &changes {
                if done.contains(&c.tip) {
                    self.left.insert(c.tip.clone(), None);
                    continue;
                }
                let reader_named = kept.as_ref().is_some_and(|k| k.project.reader_ms(&c.author).is_some());
                let row = fleetd_land::words::say_left(&trunk, reader_named, c, why, now_ms.saturating_sub(*at) / 60_000);
                let author = c.author.split_whitespace().next().unwrap_or_default();
                rows.entry((author, self.left.contains_key(&c.tip))).or_default().push((&c.tip, row));
            }
            for ((author, again), rows) in rows {
                let tips = rows.iter().map(|(tip, _)| tip.as_str()).collect::<Vec<_>>().join("+");
                let what = rows.iter().map(|(_, row)| row.as_str()).collect::<Vec<_>>().join(" | ");
                let tell = |seat: &str, head: &str| {
                    let text = format!("[ACT] @{seat} RED in {project}: {head}{what}");
                    (self.binds.tell)(seat, &text, &format!("land-left/{project}/{seat}/{tips}")).is_ok()
                };
                // One whose author nobody of that name reads goes to the lead at once.
                let told = if !again && !author.is_empty() && tell(author, "") {
                    Some((author != lead).then_some(now_ms))
                } else {
                    let head = if again { format!("{author} was told and did not come back: ") } else { String::new() };
                    let sent = if lead.is_empty() { (self.binds.push)(&format!("[ACT] RED in {project}: {head}{what}")) } else { tell(&lead, &head) };
                    sent.then_some(None)
                };
                match told {
                    Some(next) => self.left.extend(rows.iter().map(|(tip, _)| ((*tip).clone(), next))),
                    None => failed.push(tips),
                }
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told of refused changes that lie: {}", failed.join(" "))) }
    }

    fn tell_lints(&mut self, reds: Vec<RedLints>) -> Result<(), String> {
        let live: HashSet<&str> = reds.iter().map(|r| r.project.as_str()).collect();
        self.lints.retain(|p, _| live.contains(p.as_str()));
        for (name, f) in hold(&self.held).projects.iter_mut() {
            if !live.contains(name.as_str()) {
                f.lint_finding = None;
            }
        }
        let lead = self.landing_seat();
        let mut failed = Vec::new();
        for RedLints { project, first, job, newest, runs, failed: rests_on } in reds {
            let Some(newest_idx) = runs.len().checked_sub(1) else { continue };
            let state = self.lints.entry(project.clone()).or_insert_with(|| ProjectLints::for_stretch(first.clone()));
            if state.first != first {
                *state = ProjectLints::for_stretch(first.clone());
            }
            let run_jobs: HashSet<&str> = runs.iter().map(|r| r.job.as_str()).collect();
            state.jobs.retain(|k, _| run_jobs.contains(k.as_str()));
            let newest_parsed = match state.jobs.get(&job).cloned() {
                Some(cached) => cached,
                None => {
                    let parsed = (self.log_of)(&job).map(|log| parse_findings(&log));
                    if parsed.is_some() {
                        state.jobs.insert(job.clone(), parsed.clone());
                    }
                    parsed
                }
            };
            let told_only = newest_parsed.as_ref().is_some_and(|p| p.told_only);
            let findings = match newest_parsed {
                Some(parsed) if !parsed.findings.is_empty() => parsed.findings,
                _ if !state.told.is_empty() || !state.told_truncated.is_empty() => continue,
                _ => vec![LintFinding {
                    key: "unreadable".into(),
                    kind: FindingKind::Exact { check: None },
                    display: vec!["(what it printed did not read)".into()],
                }],
            };
            let what = if findings.iter().any(|f| f.key == "nopiece") {
                format!("job {job} is red, its log names no piece")
            } else if findings.iter().all(|f| !names_a_finding(f)) {
                format!("job {job} is red, its log names no finding")
            } else {
                lead_finding_names(&findings)
            };
            if let Some(f) = hold(&self.held).projects.get_mut(&project) {
                f.lint_told_only = told_only.then(|| job.clone());
                f.lint_finding = (!what.is_empty()).then_some(what);
            }

            let mut probes = 0usize;
            let mut blame_cache: HashMap<(String, usize), Option<BlamedLines>> = HashMap::new();
            let mut groups: BTreeMap<(usize, usize, BlameTarget), Vec<LintFinding>> = BTreeMap::new();
            for finding in findings {
                let mut first_with = newest_idx;
                let mut clean_idx = None;
                let mut bounded_out = false;
                for i in (0..newest_idx).rev() {
                    let prev_job = &runs[i].job;
                    let prev_parsed = if let Some(cached) = state.jobs.get(prev_job) {
                        cached.clone()
                    } else if probes >= PREV_LOG_PROBE_MAX {
                        bounded_out = true;
                        break;
                    } else {
                        probes += 1;
                        let parsed = (self.log_of)(prev_job).map(|log| parse_findings(&log));
                        state.jobs.insert(prev_job.clone(), parsed.clone());
                        parsed
                    };
                    match prev_parsed {
                        Some(prev) if prev.holds(&finding) => first_with = i,
                        Some(_) => {
                            clean_idx = Some(i);
                            break;
                        }
                        None => {}
                    }
                }
                let (from_idx, to_idx) = if bounded_out && clean_idx.is_none() {
                    (0, 0)
                } else {
                    (clean_idx.map_or(0, |c| c + 1), first_with)
                };
                let intro = runs[to_idx].commit.as_str();
                if state.already_told(intro, &finding) {
                    continue;
                }
                let window: Vec<(fleetd_land::kinds::ChangeId, String, Oid, Vec<String>)> = runs[from_idx..=to_idx]
                    .iter()
                    .flat_map(|r| {
                        r.landed
                            .iter()
                            .zip(r.landed_commits.iter())
                            .zip(r.landed_paths.iter())
                            .map(|(((change, author), commit), paths)| (change.clone(), author.clone(), commit.clone(), paths.clone()))
                    })
                    .collect();
                let brought = brought_by(&finding, &newest)
                    .and_then(|commit| blamed_window_lanes(&window, &[(commit.to_owned(), String::new())]));
                let target = if window.is_empty() {
                    BlameTarget::Window
                } else if let Some(lanes) = brought {
                    BlameTarget::Blamed(lanes)
                } else if let Some((raw_path, line)) = finding_file_line(&finding) {
                    let lines = blame_cache
                        .entry((raw_path.clone(), line))
                        .or_insert_with(|| (self.blame_of)(&project, &newest, &raw_path, line));
                    lines
                        .as_deref()
                        .and_then(|blamed| blamed_window_lanes(&window, blamed))
                        .map_or(BlameTarget::Window, BlameTarget::Blamed)
                } else {
                    BlameTarget::Window
                };
                let target = match (&target, finding_named_path(&finding)) {
                    (BlameTarget::Window, Some(path)) => {
                        let touched: Vec<(fleetd_land::kinds::ChangeId, String)> = window
                            .iter()
                            .filter(|(_, _, _, paths)| paths.iter().any(|p| path_matches(p, path.as_str())))
                            .map(|(change, author, _, _)| (change.clone(), author.clone()))
                            .collect();
                        if touched.is_empty() {
                            target
                        } else {
                            BlameTarget::Touched(path, touched)
                        }
                    }
                    _ => target,
                };
                let target_lanes: Vec<&fleetd_land::kinds::ChangeId> = match &target {
                    BlameTarget::Blamed(lanes) | BlameTarget::Touched(_, lanes) => lanes.iter().map(|(c, _)| c).collect(),
                    BlameTarget::Window => window.iter().map(|(c, _, _, _)| c).collect(),
                };
                if !target_lanes.is_empty()
                    && target_lanes
                        .iter()
                        .all(|c| state.asked_lanes.contains(&(c.0.clone(), finding.key.clone())))
                {
                    continue;
                }
                groups.entry((from_idx, to_idx, target)).or_default().push(finding);
            }

            let mut project_failed = false;
            for ((from_idx, to_idx, target), group) in groups {
                let intro = runs[to_idx].commit.as_str();
                let is_blamed = matches!(target, BlameTarget::Blamed(_));
                let touched_file: Option<String> = match &target {
                    BlameTarget::Touched(path, _) => Some(path.clone()),
                    _ => None,
                };
                let all_lanes: Vec<(fleetd_land::kinds::ChangeId, String)> = match target {
                    BlameTarget::Blamed(lanes) | BlameTarget::Touched(_, lanes) => lanes,
                    BlameTarget::Window => runs[from_idx..=to_idx]
                        .iter()
                        .flat_map(|r| r.landed.iter().cloned())
                        .collect(),
                };
                let due_lanes: Vec<(fleetd_land::kinds::ChangeId, String)> = if all_lanes.is_empty() {
                    Vec::new()
                } else {
                    all_lanes
                        .iter()
                        .filter(|(c, _)| group.iter().any(|f| !state.asked_lanes.contains(&(c.0.clone(), f.key.clone()))))
                        .cloned()
                        .collect()
                };
                if !all_lanes.is_empty() && due_lanes.is_empty() {
                    continue;
                }
                let mut seats: Vec<&str> = due_lanes.iter().filter_map(|(_, author)| author.split_whitespace().next()).collect();
                if seats.is_empty() {
                    seats.push(&lead);
                }
                seats.sort_unstable();
                seats.dedup();
                let landed_list: Vec<String> = due_lanes.iter().map(|(c, a)| format!("{} of {a}", c.0)).collect();
                let landed = if landed_list.is_empty() {
                    "it has never passed here".to_owned()
                } else if let Some(file) = touched_file.as_deref() {
                    format!("lanes that touched {file}: {}", landed_list.join(", "))
                } else if is_blamed {
                    format!("line brought by: {}", landed_list.join(", "))
                } else if from_idx == 0 {
                    format!("landed since it passed: {}", landed_list.join(", "))
                } else {
                    let prev = runs[from_idx - 1].commit.as_str().get(..12).unwrap_or_default();
                    format!("landed since {prev} (last check without this finding): {}", landed_list.join(", "))
                };
                let mut display_lines = Vec::new();
                for f in &group {
                    for l in &f.display {
                        if display_lines.len() >= TOLD_LINES {
                            break;
                        }
                        let clipped: String = l.chars().take(220).collect();
                        if !display_lines.contains(&clipped) {
                            display_lines.push(clipped);
                        }
                    }
                }
                let lines = display_lines.join("\n");
                let named = if group.iter().any(|f| f.key == "nopiece") {
                    format!("job {job} is red, its log names no piece")
                } else if group.iter().all(|f| !names_a_finding(f)) {
                    format!("job {job} is red, its log names no finding")
                } else {
                    lead_finding_names(&group)
                };
                let mut keys: Vec<&str> = group.iter().map(|f| f.key.as_str()).collect();
                keys.sort_unstable();
                keys.dedup();
                let sig_hash = &fleetd_infra::crypto::sha256_hex(keys.join("\n").as_bytes())[..12];
                let told = |seat: &str| {
                    let key = format!("land-lints/{project}/{seat}/{intro}/{sig_hash}");
                    // One failed answer is a red at once, so a row of one box says how sure it is: the second look is
                    // the correction, and a pass there ends the red without a word of its own.
                    // One failed answer is a red at once, so a row of one box says how sure it is: the second look is
                    // the correction, and a pass there ends the red without a word of its own.
                    let sure = if rests_on < 2 { format!("; one box so far; a second one is asked, and if it passes there, fleet q main of {project} is green again and nothing is owed") } else { String::new() };
                    let text = format!("[ACT] @{seat} {named}: the check behind main of {project} is red since {first}; newest answer {job} at {newest}. {landed}. If it is yours, cure it in a landing of its own; nothing waits for it and nothing is taken out for it. fab job log {job}{sure}\n{lines}");
                    (self.binds.tell)(seat, &text, &key).is_ok()
                };
                if seats.iter().filter(|s| !told(s)).count() == 0 || told(&lead) {
                    for f in &group {
                        state.record_told(intro, f, &due_lanes);
                    }
                } else {
                    project_failed = true;
                }
            }
            if project_failed {
                failed.push(project);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told that the lints are red: {}", failed.join(" "))) }
    }

    fn tell(&mut self, still: Vec<(String, Vec<String>)>, now: f64) -> Result<(), String> {
        let hour = ms(now) / 3_600_000;
        let mut failed = Vec::new();
        for (project, lines) in still {
            if lines.is_empty() || self.told.get(&project) == Some(&hour) {
                continue;
            }
            let seat = self.landing_seat();
            let text = format!("[ACT] @{seat} the landing system of {project} needs a person: {}. Nothing else runs the tests of main or takes a bad change out. fleet land heads {project}", lines.join("; "));
            let told = if seat.is_empty() { (self.binds.push)(&text) } else { (self.binds.tell)(&seat, &text, &format!("land-still/{project}/{hour}")).is_ok() };
            if told {
                self.told.insert(project, hour);
            } else {
                failed.push(project);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told that the landing system stands still: {}", failed.join(" "))) }
    }

    fn tell_not_tested(&mut self, projects: Vec<(String, Option<(String, String)>)>) -> Result<(), String> {
        let mut failed = Vec::new();
        for (project, due) in projects {
            let Some((spell, lead)) = due else {
                self.not_tested.remove(&project);
                continue;
            };
            if self.not_tested.get(&project).map(String::as_str) == Some(spell.as_str()) {
                continue;
            }
            let seat = self.landing_seat();
            let text = format!("[ACT] @{seat} {project}: {lead}. fleet q main {project}; fleet land heads {project}");
            let key = format!("land-not-tested/{project}/{spell}");
            let told = if seat.is_empty() { (self.binds.push)(&text) } else { (self.binds.tell)(&seat, &text, &key).is_ok() };
            if told {
                self.not_tested.insert(project, spell);
            } else {
                failed.push(project);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told that main is not tested: {}", failed.join(" "))) }
    }

    #[allow(clippy::type_complexity, reason = "the same shape heads::WatchShown gives it")]
    fn tell_parts_incomplete(&mut self, projects: Vec<(String, Option<(u64, u64, String)>)>, now: f64) -> Result<(), String> {
        let mut failed = Vec::new();
        for (project, spell) in projects {
            let Some((first, n, words)) = spell.filter(|(_, n, _)| *n >= TOLD_PARTS_INCOMPLETE) else {
                continue;
            };
            // Keyed by the spell's own first beat: told once per spell, and a spell that began after this one
            // (a part listed, or a round whose parts came whole) is new news.
            if self.parts_incomplete.get(&project) == Some(&first) {
                continue;
            }
            let seat = self.landing_seat();
            let text = format!("@{seat} {project}: {n} rounds in a row have listed their parts incomplete since {}, {words}", pt(first, now));
            let key = format!("land-parts-incomplete/{project}/{first}");
            let told = if seat.is_empty() { (self.binds.push)(&text) } else { (self.binds.tell)(&seat, &text, &key).is_ok() };
            if told {
                self.parts_incomplete.insert(project, first);
            } else {
                failed.push(project);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told that the parts listing is incomplete: {}", failed.join(" "))) }
    }

    /// Emits one line to the landing engine's owner whenever a speed metric stays over 1.5x its 7-day baseline
    /// for two looks in a row. No per-project setting, no phone push/page.
    fn tell_speed(&mut self, projects: Vec<(String, SpeedSamples)>, now: f64) -> Result<(), String> {
        let now_ms = ms(now);
        let mut failed = Vec::new();
        for (project, samples) in projects {
            let mut due: Vec<(SpeedMetric, SlowHit)> = Vec::new();
            for metric in SpeedMetric::ALL {
                let hit = match metric {
                    SpeedMetric::AskP50 => check_speed_metric(&samples.ask_to_main.iter().map(|(a, v)| (*a, *v, 0)).collect::<Vec<_>>(), LAND_WINDOW, 0.5, now_ms),
                    SpeedMetric::AskP90 => check_speed_metric(&samples.ask_to_main.iter().map(|(a, v)| (*a, *v, 0)).collect::<Vec<_>>(), LAND_WINDOW, 0.9, now_ms),
                    SpeedMetric::RoundMin => check_speed_metric(&samples.rounds, ROUND_WINDOW, 0.5, now_ms),
                    SpeedMetric::RedToOut => check_speed_metric(&samples.red_to_out.iter().map(|(a, v)| (*a, *v, 0)).collect::<Vec<_>>(), OUT_WINDOW, 0.5, now_ms),
                };
                let state = self.slow.entry((project.clone(), metric)).or_default();
                // Fault 1: a told spell is retold only after the metric has been well for a whole hour, so a single
                // look under the bar never re-fires the line.
                if state.told && state.well_since.is_some_and(|w| now_ms.saturating_sub(w) >= HOUR_MS) {
                    state.told = false;
                    state.streak = 0;
                    state.well_since = None;
                    state.spell_start = None;
                }
                if let Some(hit) = hit {
                    state.well_since = None;
                    state.streak = state.streak.saturating_add(1);
                    if state.streak >= SLOW_LOOKS && !state.told {
                        if state.spell_start.is_none() {
                            state.spell_start = Some(hit.since_ms);
                        }
                        due.push((metric, hit));
                    }
                } else {
                    state.streak = 0;
                    if state.told && state.well_since.is_none() {
                        state.well_since = Some(now_ms);
                    }
                }
            }
            if due.is_empty() {
                continue;
            }
            let seat = self.landing_seat();
            if seat.is_empty() {
                continue;
            }
            let since_ms = due.iter().map(|(_, h)| h.since_ms).min().unwrap_or(now_ms);
            let parts: Vec<String> = due
                .iter()
                .map(|(m, h)| {
                    let (before, since_ver) = samples.version_before_and_since(h.since_ms, h.end_ms, now_ms.saturating_sub(WEEK_MS));
                    let engine = format!("engine {before} -> {since_ver}");
                    let tail = if *m == SpeedMetric::RoundMin {
                        match round_work_ratio(&samples.rounds, ROUND_WINDOW, now_ms) {
                            Some(ratio) if ((1.0 - WORK_TOLERANCE)..=(1.0 + WORK_TOLERANCE)).contains(&ratio) => {
                                format!("the tests took as long as ever, each by its own clock, so why the rounds take longer is not known, {engine}")
                            }
                            _ => engine,
                        }
                    } else {
                        engine
                    };
                    format!("{} {:.1} min (7d {:.1} min), since {}, {}", m.label(), h.recent, h.week, pt(h.since_ms, now), tail)
                })
                .collect();
            let text = format!("@{seat} {project} landing slower: {}", parts.join("; "));
            let tags: Vec<&str> = due.iter().map(|(m, _)| m.key()).collect();
            // The key holds the spell's own fixed start, kept in state, so one spell is one line and a later spell of
            // the same metrics gets its own key (the chat refuses a written key with new words).
            let spell_start = due.iter().filter_map(|(m, _)| self.slow.get(&(project.clone(), *m)).and_then(|s| s.spell_start)).min().unwrap_or(since_ms);
            let key = format!("land-speed/{project}/{spell_start}/{}", tags.join("+"));
            if (self.binds.tell)(&seat, &text, &key).is_ok() {
                for (metric, _) in due {
                    if let Some(state) = self.slow.get_mut(&(project.clone(), metric)) {
                        state.told = true;
                        state.well_since = None;
                    }
                }
            } else {
                failed.push(project);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(format!("nobody was told that landing slowed down: {}", failed.join(" "))) }
    }
}

impl Body for Watch {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(EVERY);
        match self.round(secs(ctx.now)) {
            Ok(()) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

#[derive(Clone, Copy)]
enum Which {
    Main,
    Lands,
}

struct View {
    held: Held,
    which: Which,
    conf: Conf,
}

impl Body for View {
    fn run(&mut self, _: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        let now = secs(SystemTime::now());
        Some(match self.which {
            Which::Main => {
                let conf = self.conf.now();
                hold(&self.held).main_lines_with(args, now, conf.not_tested_bar(), conf.bars())
            },
            Which::Lands => hold(&self.held).lands(args, now),
        })
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        self.answer(args).map(|got| got.unwrap_or_else(|why| vec![why]))
    }
}

/// The watch, and what `fleet q main` and `fleet q lands` answer from it.
pub(super) fn mount(bones: &Bones, held: &Held, conf: &Conf, binds: &Binds, room: Option<Arc<dyn RoomPost>>) -> Result<(), String> {
    let watch = Watch::new(held, binds, conf, room);
    bones.mount(WATCH, Mount { inputs: Vec::new(), due_in: None, at_start: true, doc: "every minute: what stands still in a landing system and what its way out owes, by its log".into(), body: Box::new(watch) })?;
    for (name, which, doc) in [
        ("main", Which::Main, "whether a test is red on main, since when, and what stands still in the landing; [PROJECT] [--json], or a TEST name, which the open reds answer by name"),
        ("lands", Which::Lands, "what landed, from ask to main and from a red test to its cure [--hours H] [--json]; --project P reads that project's lands, --all every project"),
    ] {
        let view = View { held: Arc::clone(held), which, conf: conf.clone() };
        bones.project(name, 4, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: doc.into(), body: Box::new(view) })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const T: u64 = 1_798_000_000_000;
    const MIN: u64 = 60_000;

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Home {
        fn new(tag: &str) -> Self {
            let home = Self(std::env::temp_dir().join(format!("fleetd-gates-stand-{tag}-{}", std::process::id())));
            let _ = std::fs::remove_dir_all(&home.0);
            let dir = home.0.join(fleetd_land::desk::DIR);
            std::fs::create_dir_all(&dir).unwrap();
            let project = json!({"name": "toy", "url": "/x", "trunk": "main", "secrets": [], "types": [], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1});
            // Whole, so that an engine could start from it.
            let engine = json!({"look_ms": 1, "again_ms": 1, "hunts_at_once": 1, "fall_with": 1,
                "behind": {"cores": 1, "round_ms": 1, "longest_age_ms": 1, "keep_ms": 1, "guard_ms": 1, "reruns": 1, "wall_ms": 1, "guess_core_ms": 1, "danger_weight": 1, "beat_ms": 1},
                "out": {"red_runs": 1, "green_runs": 1, "cure_runs": 1, "each_at_once": 1, "commits_a_round": 1, "ask_again": 1, "guilty_a_red": 1, "out_an_hour": 1, "core_ms_a_red": 1, "wall_ms": 1, "apart_ms": 0}});
            let whole = json!({"project": project, "log": dir.join("toy.jsonl"), "fab": "fab", "list_wall_ms": 1, "tests_a_job": 1, "engine": engine,
                "door": {"check_ms": 1, "swaps": 1, "names": 1}});
            std::fs::write(dir.join("toy.json"), whole.to_string()).unwrap();
            home
        }

        /// Rows at minutes after T.
        fn log(&self, from: u64, rows: &[(u64, Value)]) {
            let path = self.0.join(fleetd_land::desk::DIR).join("toy.jsonl");
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            for (seq, (at, event)) in (from..).zip(rows) {
                writeln!(file, "{}", json!({"seq": seq, "at_ms": T + at * MIN, "event": event})).unwrap();
            }
        }
    }

    fn binds_of(home: &Path) -> Binds {
        Binds {
            tell: Arc::new(|_, _, _| Ok(())),
            push: Arc::new(|_| true),
            seal: None,
            fetch: Arc::new(|_, _, _| Ok(())),
            meter: None,
            fleet_home: home.to_path_buf(),
            fab_home: home.join("fab"),
            release_root: None,
        }
    }

    fn at(min: u64) -> f64 {
        s(T + min * MIN)
    }

    fn beats() -> Vec<(u64, Value)> {
        ["enter", "behind", "take_out", "line"].map(|part| (0, json!({"beat": {"part": part, "round": 1, "did": "went round"}}))).to_vec()
    }

    fn oid(c: char) -> String {
        c.to_string().repeat(40)
    }

    /// `git` in `dir` under a fixed identity, with any ambient `GIT_*` store vars scrubbed (the blame-store tests).
    fn git_in(dir: &Path, args: &[&str]) -> String {
        let mut cmd = std::process::Command::new("git");
        for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE"] {
            cmd.env_remove(k);
        }
        let out = cmd.current_dir(dir).args(args)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "dev@example.invalid")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "dev@example.invalid")
            .output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn landed(id: &str, c: char, parent: char, min: u64) -> (u64, Value) {
        (min, json!({"landed": {"change": id, "author": "ann", "place": {"commit": oid(c), "tree": oid('d'), "parent": oid(parent)},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}}))
    }

    fn answered(c: char, parent: char, answer: &str, min: u64) -> (u64, Value) {
        (min, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": {"commit": oid(c), "tree": oid('d'), "parent": oid(parent)},
            "answer": answer, "runner": "r", "job": "job_1", "started_ms": T, "ended_ms": T + min * MIN, "core_ms": 1}}))
    }

    /// The three parts that must go round, each beating at minute `min`.
    fn beats_at(min: u64) -> Vec<(u64, Value)> {
        ["enter", "behind", "take_out"].map(|part| (min, json!({"beat": {"part": part, "round": 1, "did": "went round"}}))).to_vec()
    }

    fn beat_of(part: &str, did: &str, min: u64) -> (u64, Value) {
        (min, json!({"beat": {"part": part, "round": 1, "did": did}}))
    }

    fn asked(id: &str, min: u64) -> (u64, Value) {
        (min, json!({"asked": {"id": id, "project": "toy", "author": "ann", "author_family": "x", "tip": oid('a'), "base": oid('b'), "asked_at_ms": T + min * MIN}}))
    }

    /// The place of the nth head: oids of their own, which a hex digit repeated forty times can not give eight times, and the null oid is none.
    fn head_of(n: u64) -> Value {
        json!({"commit": format!("{:040x}", n + 16), "tree": format!("{:040x}", n + 200), "parent": format!("{:040x}", n + 15)})
    }

    /// A landing of the nth head, which touches a file, with a test chosen for it or none.
    fn landed_for(n: u64, chosen: bool) -> (u64, Value) {
        let chosen = if chosen { json!([["p", "suite", "m::it_holds"]]) } else { json!([]) };
        (n, json!({"landed": {"change": format!("lane/{n}"), "author": "ann", "place": head_of(n),
            "touched": {"paths": ["src/a.rs"], "parts": [], "dangers": []}, "chosen": chosen, "asked_at_ms": T, "waited": []}}))
    }

    fn passed_on(n: u64) -> (u64, Value) {
        (n, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": head_of(n), "answer": "passed", "runner": "r", "job": "job_1", "started_ms": T, "ended_ms": T + n * MIN, "core_ms": 1}}))
    }

    /// What the watch says a log needs when it is looked at in minute `now`, and that the incident `land-still` says the same.
    fn owed(tag: &str, rows: &[(u64, Value)], now: u64) -> Vec<String> {
        let home = Home::new(tag);
        home.log(1, rows);
        let held = Held::default();
        hold(&held).look(&home.0, at(now));
        let needs = hold(&held).projects["toy"].needs(at(now));
        let (_, incident) = hold(&held).still(at(now));
        // The incident says what the page says, or the board reads green over a page.
        assert_eq!(needs.is_empty(), !incident.contains("RED"), "page {needs:?} against incident {incident}");
        needs
    }

    /// danger: false-green: a change was asked and nobody answered, and only a red test of main without a hunt was ever paged
    #[test]
    fn an_enter_with_no_answer_is_paged_and_a_young_one_or_an_answered_one_is_not() {
        let mut rows = beats_at(0);
        rows.extend([asked("lane/a", 1)]);
        rows.extend(beats_at(11));
        // Eleven minutes of silence is past the ten that a red may lie.
        let told = owed("enter-old", &rows, 12);
        assert!(told.iter().any(|l| l.contains("enter") && l.contains("have no answer")), "{told:?}");
        // Four minutes is a change at its work.
        let mut young = beats_at(0);
        young.extend([asked("lane/a", 1)]);
        young.extend(beats_at(4));
        assert_eq!(owed("enter-young", &young, 5), Vec::<String>::new());
        // It landed: nothing is owed to it.
        let mut done = rows.clone();
        done.extend([landed("lane/a", 'a', 'e', 11), answered('a', 'e', "passed", 11)]);
        assert_eq!(owed("enter-done", &done, 12), Vec::<String>::new());
    }

    /// danger: false-green: eight landings in a row ran no test at all and the watch said every part went round
    #[test]
    fn landings_with_no_test_chosen_are_paged_and_ones_with_tests_are_not() {
        let line = |chosen: bool| {
            let mut rows = beats_at(0);
            for n in 0..8 {
                rows.extend([landed_for(n, chosen), passed_on(n)]);
            }
            rows.extend(beats_at(19));
            rows
        };
        let told = owed("choose-none", &line(false), 20);
        assert!(told.iter().any(|l| l.contains("choose") && l.contains("no test was chosen")), "{told:?}");
        assert_eq!(owed("choose-some", &line(true), 20), Vec::<String>::new());
    }

    /// danger: false-green: a head stands on main and no round ever asks a test on it
    #[test]
    fn a_head_that_no_test_was_asked_on_is_paged_and_one_that_was_asked_is_not() {
        let line = |answer: bool| {
            let mut rows = beats_at(0);
            rows.push(landed("lane/a", 'a', 'e', 0));
            if answer {
                rows.push(answered('a', 'e', "passed", 1));
            }
            rows.extend(beats_at(11));
            rows
        };
        let told = owed("head-never", &line(false), 12);
        assert!(told.iter().any(|l| l.contains("behind") && l.contains("no test was asked")), "{told:?}");
        assert_eq!(owed("head-asked", &line(true), 12), Vec::<String>::new());
    }

    /// danger: false-green: a quiet landing system with nothing to do is paged by the very part that learned to page
    #[test]
    fn a_quiet_landing_system_with_nothing_to_land_owes_nothing() {
        let mut rows = beats_at(0);
        rows.extend(beats_at(29));
        assert_eq!(owed("quiet", &rows, 30), Vec::<String>::new());
    }

    /// danger: stuck: the check behind main hangs for hours; nothing watched it, because only the parts of the engine's first three beat
    #[test]
    fn a_stuck_lint_or_scan_is_paged_and_one_that_goes_round_is_not() {
        let line = |lints: u64, scans: u64| {
            let mut rows = beats_at(0);
            rows.extend([beat_of("lints", "begins, built from x", 0), beat_of("scans", "begins, built from x", 0)]);
            rows.extend([beat_of("lints", "still asking the check of main, 3 s", lints), beat_of("scans", "no commit past the door waits", scans)]);
            rows.extend(beats_at(11));
            rows
        };
        let told = owed("stuck-both", &line(1, 1), 12);
        assert!(told.iter().any(|l| l.contains("the part lints stands still")), "{told:?}");
        assert!(told.iter().any(|l| l.contains("the part scans stands still")), "{told:?}");
        let told = owed("stuck-lints", &line(1, 11), 12);
        assert!(told.iter().any(|l| l.contains("the part lints stands still")) && told.iter().all(|l| !l.contains("scans")), "{told:?}");
        assert_eq!(owed("lints-ok", &line(11, 11), 12), Vec::<String>::new());
    }

    /// danger: false-green: an engine that died, or a log nobody writes, must ring, and nothing else would run main's tests
    #[test]
    fn a_dead_landing_system_is_a_red_line_within_ten_minutes_and_its_seat_is_told_once_an_hour() {
        let home = Home::new("dead");
        let held = Held::default();
        assert_eq!(hold(&held).still(at(0)).0, None, "a watch that never looked knows nothing");
        home.log(1, &beats());
        hold(&held).look(&home.0, at(1));
        assert_eq!(hold(&held).still(at(1)).0, Some(true));
        hold(&held).look(&home.0, at(9));
        let (well, said) = hold(&held).still(at(9));
        assert_eq!(well, Some(false));
        assert!(["enter", "behind", "take_out"].iter().all(|part| said.contains(&format!("the part {part} stands still"))), "{said}");
        // The watch itself asleep is red too, whatever it held.
        assert_eq!(hold(&held).still(at(30)).0, Some(false));

        std::fs::create_dir_all(home.0.join("fab/_global")).unwrap();
        std::fs::write(home.0.join("fab/_global/settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "seat-e"}"#).unwrap();
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |seat, _, key| {
                sink.lock().unwrap().push((seat.into(), key.into()));
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let still = vec![("toy".to_owned(), vec!["RED: the part line stands still".to_owned()])];
        watch.tell(still.clone(), at(9)).unwrap();
        watch.tell(still, at(10)).unwrap();
        assert_eq!(*told.lock().unwrap(), [("seat-e".to_owned(), format!("land-still/toy/{}", (T + 9 * MIN) / 3_600_000))]);
    }

    /// danger: release: the project's row was changed and the engine's own settings were not. The engine that runs goes on with the
    /// old ones, every part goes round, and at the next restart or reboot none can start.
    #[test]
    fn an_engine_that_could_not_start_again_is_told_while_it_still_runs() {
        let home = Home::new("starts-again");
        let rows: Vec<_> = (0..15).flat_map(|n| beats().into_iter().map(move |(_, beat)| (n * 6, beat))).collect();
        home.log(1, &rows);
        let held = Held::default();
        let look = |min| {
            hold(&held).look(&home.0, at(min));
            let watch = hold(&held);
            assert_eq!(watch.still(at(min)).0, Some(true), "every part goes round");
            watch.projects["toy"].needs(at(min))
        };
        assert_eq!((look(1), look(12)), (vec![], vec![]), "its settings are the project's");
        let settings = home.0.join(fleetd_land::desk::DIR).join("toy.json");
        let text = std::fs::read_to_string(&settings).unwrap();
        std::fs::write(&settings, text.replace("\"/x\"", "\"https://example.invalid/toy\"")).unwrap();
        assert_eq!(look(13), Vec::<String>::new(), "whoever changes both writes one after the other");
        let said = look(22).join("; ");
        assert!(said.contains("no engine can start here: ") && said.contains("The one that runs goes on until"), "{said:?}");
        std::fs::write(&settings, &text).unwrap();
        assert_eq!(look(23), Vec::<String>::new(), "made the same again, nothing is owed");
        for (key, min) in [("out_an_hour", 30), ("hunts_at_once", 50), ("cores", 70)] {
            std::fs::write(&settings, text.replace(&format!("\"{key}\":1"), &format!("\"{key}\":0"))).unwrap();
            assert_eq!(look(min), Vec::<String>::new());
            let said = look(min + 9).join("; ");
            assert!(said.contains(&format!("{key} is 0")), "a zero that ends a part without a word: {said:?}");
            std::fs::write(&settings, &text).unwrap();
            look(min + 10);
        }
    }

    /// danger: release: the engine is refused at each start because its settings are not the project's row, and whoever is paged reads
    /// only that a part stands still
    #[test]
    fn the_page_says_why_no_engine_can_start() {
        let home = Home::new("starts");
        home.log(1, &beats());
        let held = Held::default();
        let settings = home.0.join(fleetd_land::desk::DIR).join("toy.json");
        let text = std::fs::read_to_string(&settings).unwrap().replace("\"/x\"", "\"https://example.invalid/toy\"");
        std::fs::write(&settings, text).unwrap();
        hold(&held).look(&home.0, at(20));
        let said = hold(&held).still(at(20)).1;
        assert!(said.contains("no engine can start here: ") && said.contains("the part behind stands still"), "{said}");
        // Its settings file is gone and the project is still one that lands here.
        std::fs::remove_file(&settings).unwrap();
        std::fs::write(home.0.join("_global/settings.json"), json!({"land.next.projects": ["toy={}", "never={}"]}).to_string()).unwrap();
        hold(&held).look(&home.0, at(21));
        let (well, said) = hold(&held).still(at(21));
        assert!(well == Some(false) && said.contains("toy.json is not there") && !said.contains("never"), "{said}");
        // A partial settings file (without "project" or without "log") is still seen by the watch.
        let project = json!({"url": "/x", "trunk": "main", "secrets": [], "types": [], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1});
        std::fs::write(home.0.join("_global/settings.json"), json!({"land.next.projects": [format!("toy={project}")]}).to_string()).unwrap();
        let fab = home.0.join("_global/artifacts/fleet/runtime/live/entry-points/fab");
        std::fs::create_dir_all(fab.parent().unwrap()).unwrap();
        std::fs::write(&fab, "").unwrap();
        let orders = home.0.join(fleetd_land::desk::DIR).join("toy.orders");
        std::fs::create_dir_all(&orders).unwrap();
        std::fs::write(orders.join("engine"), "").unwrap();
        home.log(5, &beats_at(22));
        for partial in [json!({"engine": {"out": {"green_runs": 5}}}), json!({"project": {"name": "toy", "url": "/x", "trunk": "main", "secrets": [], "types": [], "test": ["x"], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1}})] {
            std::fs::write(&settings, partial.to_string()).unwrap();
            hold(&held).look(&home.0, at(23));
            let (well, said) = hold(&held).still(at(23));
            assert!(well == Some(true) && hold(&held).projects.contains_key("toy"), "partial {partial}: {well:?} {said}");
        }
    }

    /// danger: false-green: a red test of main that nobody mends must become a red line, whatever became of its hunt
    #[test]
    fn a_red_test_of_main_rings_after_its_minutes_and_its_cure_ends_it() {
        let home = Home::new("red");
        let held = Held::default();
        home.log(1, &[landed("lane/a", 'a', 'e', 0), answered('a', 'e', "passed", 1), landed("lane/b", 'b', 'a', 2), answered('b', 'a', "failed", 3)]);
        hold(&held).look(&home.0, at(4));
        assert_eq!(hold(&held).main_red(at(4), 20.0).0, Some(true));
        assert!(hold(&held).main_lines(&[], at(4)).unwrap()[0].starts_with("main of toy is RED since "));
        // A word that is no project is a TEST name: the open reds answer it by name, with its job and its first red.
        let by_name = hold(&held).main_lines(&["m::it_holds".to_owned()], at(4)).unwrap().join("; ");
        assert!(by_name.starts_with("toy: RED p suite m::it_holds for ") && by_name.contains("job_1") && by_name.contains("lane/b"), "{by_name}");
        let unmatched = hold(&held).main_lines(&["no_such_test".to_owned()], at(4)).unwrap_err();
        assert!(unmatched.starts_with("no open red matches no_such_test, main UNKNOWN at bbbbbbbbbbbb"), "{unmatched}");
        hold(&held).look(&home.0, at(24));
        let (well, said) = hold(&held).main_red(at(24), 20.0);
        assert_eq!(well, Some(false));
        assert!(said.contains("m::it_holds") && said.contains("job_1") && said.contains("lane/b"), "{said}");

        let needs = hold(&held).projects["toy"].needs(at(24));
        assert!(needs.iter().any(|l| l.contains("1 reds of main have no hunt, the oldest for ")), "{needs:?}");

        home.log(5, &[landed("lane/c", 'c', 'b', 25), answered('c', 'b', "passed", 33)]);
        hold(&held).look(&home.0, at(34));
        assert_eq!(hold(&held).main_red(at(34), 20.0).0, Some(true));
        let lands: Value = serde_json::from_str(&hold(&held).lands(&["--json".to_owned()], at(34)).unwrap()[0]).unwrap();
        assert_eq!((&lands["landed"], &lands["recovery"]["completed_episodes"], &lands["recovery"]["p50_min"]), (&json!(3), &json!(1), &json!(30.0)), "{lands}");
        assert_eq!(lands["recovery"]["judged_lands"], 3);
        // Both surfaces of one fact say whose change each is: the JSON row carries the project, and the plain
        // row names it in front, so a reader of one project's list never attributes a change to another's.
        assert_eq!(lands["rows"][0]["project"], json!("toy"), "{lands}");
        let plain = hold(&held).lands(&[], at(34)).unwrap();
        let change = plain.iter().find(|l| l.contains("lane/a")).unwrap();
        assert!(change.trim_start().starts_with("toy "), "every change line says whose it is: {change}");
        // Red from minute 3 to 33; from 3 to 25 nobody wrote a row either, which is no second count.
        assert_eq!(hold(&held).main_lines(&[], at(34)).unwrap()[1], "over 24h: red 30 min in 1 spell(s), 1 of them over 15 min, unknown 0 min, covered 34 of 1440 min; bars 24h: half 30 min (bar 3 min), nine-of-ten 30 min (bar 8 min), no-red 12% (bar 90%), spells over 15 min 1 (bar 3), prev 24h: unknown");

        let round = |min: u64, asked: u64, answered: u64, due: u64| {
            let did = format!("head {}: {answered} passed, 0 failed, 0 not answered in 1 core s; {due} due, 0 late, 0 red", oid('e'));
            (min, json!({"beat": {"part": "behind", "round": 1, "did": did, "ended": {"asked": asked, "answered": answered}}}))
        };
        // A red test stands beside the rounds: the sentence rides the project's red line, so the project must be
        // red. The fold mends a test and never re-opens the same one, so the standing red is a test of its own,
        // failed at minute 36 on a commit that landed ('c'), and never answered again.
        let stood_red = (36, json!({"answered": {"check": {"test": ["p", "suite", "m::stands_red"]},
            "place": {"commit": oid('c'), "tree": oid('d'), "parent": oid('b')},
            "answer": "failed", "runner": "r", "job": "job_2", "started_ms": T, "ended_ms": T + 36 * MIN, "core_ms": 1}}));
        // The parts stand fresh at minute 37: a part whose last beat is older than SILENT_MS reads as standing
        // still, and the project would read UNKNOWN beside its red (STILL_MS is 8 min). The behind part is the
        // rounds themselves; enter and take_out beat beside them.
        let fresh = |min: u64| ["enter", "take_out"].map(|part| (min, json!({"beat": {"part": part, "round": 1, "did": "went round"}}))).to_vec();
        // The first argument is the SEQ the log continues from (scan_delta faults on a seq that is not the next),
        // not the minute: the rows above reached seq 6, so these start at 7 and the next block at 12.
        // Two rounds cut at the time limit, each 5 asked and 1 answered (4 without an answer), 4 due.
        home.log(7, &fresh(35).into_iter().chain([round(35, 5, 1, 4), round(36, 5, 1, 4), stood_red]).collect::<Vec<_>>());
        hold(&held).look(&home.0, at(37));
        let line = hold(&held).main_lines(&[], at(37)).unwrap().remove(0);
        assert!(line.contains("; the last 2 round(s) ended at their time limit, 4 test(s) without an answer"), "{line}");
        let j: Value = serde_json::from_str(&hold(&held).main_lines(&["--json".into()], at(37)).unwrap()[0]).unwrap();
        assert_eq!((&j[0]["round_due_streak"], &j[0]["round_due"]), (&json!(2), &json!(4)), "{j}");
        // Round 95's end: asked 20122 = answered 20122, yet 23 due. It answered all it asked, so it is NOT cut,
        // and the sentence must NOT fire — `due` alone is not a time limit.
        home.log(12, &[round(38, 20122, 20122, 23)]);
        hold(&held).look(&home.0, at(39));
        let line = hold(&held).main_lines(&[], at(39)).unwrap().remove(0);
        assert!(!line.contains("ended at their time limit"), "a round that answered all it asked is not cut, however many are due: {line}");

        let mended = (46, json!({"answered": {"check": {"test": ["p", "suite", "m::stands_red"]},
            "place": {"commit": oid('c'), "tree": oid('d'), "parent": oid('b')},
            "answer": "passed", "runner": "r", "job": "job_2", "started_ms": T, "ended_ms": T + 46 * MIN, "core_ms": 1}}));
        home.log(13, &[mended].into_iter().chain(fresh(46)).collect::<Vec<_>>());
        hold(&held).look(&home.0, at(47));
        let day = hold(&held).main_lines(&[], at(47)).unwrap().remove(1);
        assert!(day.contains("bars 24h: half 10 min (bar 3 min), nine-of-ten 30 min (bar 8 min)"), "{day}");
        assert!(day.contains("prev 24h: unknown"), "a window the replay never read says unknown, not green: {day}");
        // With the bars asked of the settings, the numbers stand beside their bars, and a setting moves a bar.
        let mut tight = Conf::read(&|_| None);
        tight.bars_half_min = 1.0;
        tight.bars_nine_min = 2.0;
        tight.bars_no_red_pct = 95.0;
        tight.bars_spells = 5;
        let day = hold(&held).main_lines_with(&[], at(47), NotTestedBar::default(), tight.bars()).unwrap().remove(1);
        assert!(day.contains("half 10 min (bar 1 min), nine-of-ten 30 min (bar 2 min)"), "{day}");
        assert!(day.contains("spells over 15 min 1 (bar 5)"), "{day}");
    }

    /// danger: reached-people: the lints failed on 34 heads in a row while `fleet q main` said green
    #[test]
    fn a_red_check_behind_main_is_said_red_with_its_job_and_told_once_with_its_lines() {
        let home = Home::new("lints");
        let held = Held::default();
        let lints = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        home.log(1, &beats());
        home.log(5, &[
            landed("lane/a", 'a', 'e', 1), answered('a', 'e', "passed", 2), lints('a', 'e', "passed", "job_a", 2),
            landed("lane/b", 'b', 'a', 3), answered('b', 'a', "passed", 4), lints('b', 'a', "failed", "job_b1", 4), lints('b', 'a', "failed", "job_b2", 5),
        ]);
        let told: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |_: &str, text: &str, key: &str| {
                if key.starts_with("land-lints/") {
                    hold(&sink).push(text.to_owned());
                }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let logs: Arc<HashMap<String, String>> = Arc::new(HashMap::from([
            ("job_b2".into(), "FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3606: unlisted\n".into()),
            ("job_c".into(), "FAIL state-census: 1 finding(s)\n  STATE_ORPHAN chatdelivery.rs:464: orphan\n".into()),
        ]));
        let lr = Arc::clone(&logs);
        watch.log_of = Arc::new(move |job| lr.get(job).cloned());
        watch.round(at(6)).unwrap();
        let first = hold(&held).main_lines(&[], at(6)).unwrap().remove(0);
        assert!(first.starts_with("main of toy is RED since ") && first.contains(": STORE_UNDECLARED lanefill.rs:3606: the check behind main is RED since") && first.contains("no test of toy is red; main at ") && !first.contains("unlisted") && first.contains("job_b2"), "{first}");
        let facts: Value = serde_json::from_str(&hold(&held).main_lines(&["--json".to_owned()], at(6)).unwrap()[0]).unwrap();
        assert_eq!((&facts[0]["state"], &facts[0]["tests"], &facts[0]["check"], &facts[0]["line"]), (&json!("red"), &json!(0), &json!(true), &json!(first)), "{facts}");
        assert!(facts[0]["since"].as_f64().is_some_and(|t| t < at(6)), "{facts}");

        home.log(12, &[landed("lane/c", 'c', 'b', 7), answered('c', 'b', "passed", 8), lints('c', 'b', "failed", "job_c", 8), beat_of("lints", "still asking the check of main at dddddddddddd, 60 s", 8)]);
        watch.round(at(9)).unwrap();
        // Bound the value, never the guard: a guard held while an assertion fails would take the sink's
        // lock a second time inside `Debug`, and the test would hang instead of failing.
        let told = hold(&told).clone();
        // The red moved to job_c, so this is new news and is told again: once per answer, never once ever.
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].contains("[ACT] @ann STORE_UNDECLARED lanefill.rs:3606: the check behind main of toy is red since") && !told[0].contains("STATE_ORPHAN"), "{}", told[0]);
        assert!(told[1].contains("[ACT] @ann STATE_ORPHAN chatdelivery.rs:464: the check behind main of toy is red since") && !told[1].contains("STORE_UNDECLARED"), "{}", told[1]);
        // The q main line stands the new finding where the old one stood.
        let first_now = hold(&held).main_lines(&[], at(9)).unwrap().remove(0);
        assert!(first_now.starts_with("main of toy is RED since ") && first_now.contains("STATE_ORPHAN chatdelivery.rs:464") && !first_now.contains("STORE_UNDECLARED") && !first_now.contains("orphan") && first_now.contains("; asked again now at dddddddddddd, 60 s; "), "{first_now}");
        assert!(told[1].contains("newest answer job_c") && !told[1].contains("job_b2"), "{}", told[1]);
    }

    #[test]
    fn tell_lints_keys_each_seat_dm_distinctly() {
        let home = Home::new("lints-distinct-keys");
        let held = Held::default();
        let lints = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        let mut landed_home = landed("lane/b", 'b', 'a', 3);
        landed_home.1["landed"]["author"] = json!("seat-beta");
        let mut landed_land = landed("lane/c", 'c', 'b', 4);
        landed_land.1["landed"]["author"] = json!("seat-alpha");
        home.log(1, &beats());
        home.log(5, &[
            landed("lane/a", 'a', 'e', 1), answered('a', 'e', "passed", 2), lints('a', 'e', "passed", "job_a", 2),
            landed_home, answered('b', 'a', "passed", 3),
            landed_land, answered('c', 'b', "passed", 4), lints('c', 'b', "failed", "job_c1", 5), lints('c', 'b', "failed", "job_c2", 6),
        ]);
        let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |seat: &str, text: &str, key: &str| {
                if key.starts_with("land-lints/") {
                    hold(&sink).push((seat.to_owned(), key.to_owned(), text.to_owned()));
                }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        watch.log_of = Arc::new(|_| Some("src/x.rs:1:2: warning: unused\n".to_owned()));
        watch.round(at(6)).unwrap();
        // Bound the value, never the guard: a guard held while an assertion fails would take this sink's
        // lock again inside `Debug`, and the test would hang past fab's silent bound instead of failing.
        let rows = hold(&told).clone();
        assert_eq!(rows.len(), 2, "both authors must be told: {rows:?}");
        assert_ne!(
            rows[0].1, rows[1].1,
            "distinct DM seats must not share one operation key (collides keyed_id across DM lanes): {rows:?}"
        );
        // danger: stale head: this stretch went red twice, on job_c1 and then job_c2. Speaking the
        // first of them tells a seat to cure code that is no longer what stands red.
        assert!(
            rows.iter().all(|(_, _, text)| text.contains("job_c2") && !text.contains("job_c1")),
            "the newest answer must be the one that speaks: {rows:?}"
        );
        // danger: told twice: the same lines are not new news, so the next round says nothing.
        watch.round(at(7)).unwrap();
        assert_eq!(hold(&told).len(), 2, "the same failing lines must not be told twice: {rows:?}");
    }

    #[test]
    fn a_told_line_that_names_its_landing_tells_that_author_alone() {
        let lints = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        let by = |id: &str, c: char, parent: char, author: &str, min: u64| {
            let mut row = landed(id, c, parent, min);
            row.1["landed"]["author"] = json!(author);
            row
        };
        let red = |words: String| format!("FAIL told-only: a rule about our own text does not hold\n  TOLD p::m::t: a page names seats.gone_mb{words}\n");
        // What the line ends with, and who is told of it.
        for (name, brought, want) in [
            ("told-bare", None, &["seat-alpha", "seat-beta"][..]),
            ("told-outside", Some('9'), &["seat-alpha", "seat-beta"][..]),
            ("told-inside", Some('b'), &["seat-beta"][..]),
            ("told-newest", Some('H'), &["seat-alpha"][..]),
        ] {
            let home = Home::new(name);
            let held = Held::default();
            home.log(1, &beats());
            home.log(5, &[
                landed("lane/a", 'a', 'e', 1), answered('a', 'e', "passed", 2), lints('a', 'e', "passed", "job_a", 2),
                by("lane/b", 'b', 'a', "seat-beta", 3), answered('b', 'a', "passed", 3),
                by("lane/c", 'c', 'b', "seat-alpha", 4), answered('c', 'b', "passed", 4), lints('c', 'b', "failed", "job_c1", 5), lints('c', 'b', "failed", "job_c2", 6),
            ]);
            let told: Arc<Mutex<Vec<String>>> = Arc::default();
            let sink = Arc::clone(&told);
            let binds = Binds {
                tell: Arc::new(move |seat: &str, _: &str, key: &str| {
                    if key.starts_with("land-lints/") {
                        hold(&sink).push(seat.to_owned());
                    }
                    Ok(())
                }),
                ..binds_of(&home.0)
            };
            let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
            // The next check says the same red, and by then git names another landing for its word.
            watch.log_of = Arc::new(move |job| {
                let c = if job == "job_f" { Some('c') } else { brought };
                Some(red(c.map_or_else(String::new, |c| format!(" (brought by {})", if c == 'H' { "HEAD".to_owned() } else { oid(c).as_str().to_owned() }))))
            });
            watch.round(at(6)).unwrap();
            let mut seats = hold(&told).clone();
            seats.sort_unstable();
            assert_eq!(seats, want, "{name}");
            if brought == Some('b') {
                home.log(20, &[by("lane/f", 'f', 'c', "seat-gamma", 7), answered('f', 'c', "passed", 7), lints('f', 'c', "failed", "job_f", 8)]);
                watch.round(at(9)).unwrap();
                let after = hold(&told).clone();
                assert_eq!(after, want, "other hex in the words is the same red: nobody is told again");
            }
        }
    }

    #[test]
    fn a_red_that_only_tells_is_no_red_main() {
        let lint = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        let told = "FAIL told-only: a rule about our own text does not hold\n  TOLD p::m::t: a page names seats.gone_mb\n";
        let beside = "FAIL store-placement: 1 finding(s)\n  STORE_UNLISTED .state/t.json: unlisted\n";
        let end = |mac: u8| format!("front-starts-once 0, checks/run 0, mac {mac}, tells 1\n");
        for (name, log, red) in [
            ("only-told", format!("{told}{}", end(0)), false),
            ("told-and-a-finding", format!("{beside}{told}{}", end(0)), true),
            ("told-and-a-red-piece", format!("{told}{}", end(101)), true),
            ("a-header-alone", format!("FAIL store-placement: 1 finding(s)\n{}", end(0)), true),
        ] {
            let home = Home::new(name);
            let held = Held::default();
            home.log(1, &beats());
            home.log(5, &[
                landed("lane/a", 'a', 'e', 1), answered('a', 'e', "passed", 2), lint('a', 'e', "passed", "job_ok", 2),
                landed("lane/b", 'b', 'a', 3), answered('b', 'a', "passed", 4),
                lint('b', 'a', "failed", "job_j1", 4), lint('b', 'a', "failed", "job_j2", 5),
            ]);
            let binds = binds_of(&home.0);
            let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
            watch.log_of = Arc::new(move |_| Some(log.clone()));
            watch.round(at(6)).unwrap();
            let line = hold(&held).main_lines(&[], at(6)).unwrap().remove(0);
            let facts: Value = serde_json::from_str(&hold(&held).main_lines(&["--json".to_owned()], at(6)).unwrap().remove(0)).unwrap();
            assert_eq!(line.starts_with("main of toy is RED since "), red, "{name}: {line}");
            assert_eq!((&facts[0]["state"], &facts[0]["check"]), (&json!(if red { "red" } else { "green" }), &json!(red)), "{name}: {facts}");
            if !red {
                assert!(line.starts_with("main of toy is green at ") && line.contains("; only told: TOLD p::m::t"), "{line}");
                assert!(facts[0]["told"].as_str().is_some_and(|t| t.starts_with("TOLD p::m::t")), "{facts}");
            }
        }
    }

    /// danger: false-green: `fleet q main` says "green" of a head; it must say how many of the head's
    /// tests have an answer that holds there — a test that did not run again on the same inputs still
    /// counts, one with no answer does not — and how the last whole round ended.
    #[test]
    fn the_green_line_says_how_many_of_the_head_have_answered_and_the_last_round() {
        let home = Home::new("green");
        let held = Held::default();
        let place = |c: char, parent: char| json!({"commit": oid(c), "tree": oid('d'), "parent": oid(parent)});
        let test = |name: &str| json!(["p", "suite", name]);
        let listed = |min: u64, c: char, parent: char, reads: Value| {
            (min, json!({"listed": {"place": place(c, parent), "reads": reads, "guards": [], "gone": []}}))
        };
        let passed_on = |min: u64, c: char, parent: char, name: &str, inputs: &str| {
            (min, json!({"answered": {"check": {"test": test(name)}, "place": place(c, parent), "answer": "passed", "inputs": inputs,
                "runner": "r", "job": "job_1", "started_ms": T, "ended_ms": T + min * MIN, "core_ms": 1}}))
        };
        let part_beat = |min: u64, part: &str| (min, json!({"beat": {"part": part, "round": 2, "did": "went round"}}));
        let reads_ab = json!([[test("one"), "d1"], [test("two"), "d2"]]);
        home.log(1, &beats());
        home.log(5, &[
            landed("lane/a", 'a', 'e', 1),
            listed(2, 'a', 'e', reads_ab.clone()),
            passed_on(3, 'a', 'e', "one", "d1"),
            landed("lane/b", 'b', 'a', 4),
            listed(5, 'b', 'a', reads_ab),
            part_beat(5, "enter"),
            part_beat(5, "behind"),
            part_beat(5, "take_out"),
            part_beat(5, "line"),
        ]);
        hold(&held).look(&home.0, at(6));
        let first = hold(&held).main_lines(&[], at(6)).unwrap().remove(0);
        assert_eq!(first, "main of toy is green at bbbbbbbbbbbb: no listed test of it is red, 1 of 2 have answered there; no whole round has ended yet", "{first}");

        // Two's pass on a's inputs holds for b though it never ran there; the round behind ends clean.
        let did = format!("head {}: 2 passed, 0 failed, 0 not answered in 1 core s; 0 due, 0 late, 0 red", oid('b'));
        home.log(14, &[
            passed_on(6, 'a', 'e', "two", "d2"),
            (7, json!({"beat": {"part": "behind", "round": 3, "did": did, "ended": {"asked": 2, "answered": 2}}})),
            part_beat(7, "enter"),
            part_beat(7, "take_out"),
            part_beat(7, "line"),
        ]);
        hold(&held).look(&home.0, at(8));
        let first = hold(&held).main_lines(&[], at(8)).unwrap().remove(0);
        assert!(first.starts_with("main of toy is green at bbbbbbbbbbbb: no listed test of it is red, 2 of 2 have answered there; whole round last ended at bbbbbbbbbbbb ("), "{first}");
        assert!(first.contains("): 2 asked and 2 answered, green"), "{first}");
        assert!(first.contains(" PT"), "{first}");
    }

    #[test]
    fn the_round_line_names_skipped_and_unanswered_when_a_round_left_any() {
        let home = Home::new("round-skipped");
        let held = Held::default();
        let place = |c: char, parent: char| json!({"commit": oid(c), "tree": oid('d'), "parent": oid(parent)});
        let test = |name: &str| json!(["p", "suite", name]);
        let listed = |min: u64, c: char, parent: char, reads: Value| {
            (min, json!({"listed": {"place": place(c, parent), "reads": reads, "guards": [], "gone": []}}))
        };
        let passed_on = |min: u64, c: char, parent: char, name: &str, inputs: &str| {
            (min, json!({"answered": {"check": {"test": test(name)}, "place": place(c, parent), "answer": "passed", "inputs": inputs,
                "runner": "r", "job": "job_1", "started_ms": T, "ended_ms": T + min * MIN, "core_ms": 1}}))
        };
        let part_beat = |min: u64, part: &str| (min, json!({"beat": {"part": part, "round": 2, "did": "went round"}}));
        let reads_ab = json!([[test("one"), "d1"], [test("two"), "d2"]]);
        home.log(1, &beats());
        home.log(5, &[
            landed("lane/a", 'a', 'e', 1),
            listed(2, 'a', 'e', reads_ab.clone()),
            passed_on(3, 'a', 'e', "one", "d1"),
            landed("lane/b", 'b', 'a', 4),
            listed(5, 'b', 'a', reads_ab),
            part_beat(5, "enter"),
            part_beat(5, "behind"),
            part_beat(5, "take_out"),
            part_beat(5, "line"),
        ]);
        hold(&held).look(&home.0, at(6));
        // One round with two skipped and one unanswered: the outcome names both past the answered/due head.
        // The seq continues from the first block (seq 1..13 used there).
        let did = format!("head {}: 5 passed, 0 failed, 1 not answered in 1 core s; 0 due, 0 late, 0 red, 2 skipped by themselves", oid('b'));
        home.log(14, &[
            passed_on(6, 'a', 'e', "two", "d2"),
            (7, json!({"beat": {"part": "behind", "round": 3, "did": did, "ended": {"asked": 7, "answered": 6}}})),
            part_beat(7, "enter"),
            part_beat(7, "take_out"),
            part_beat(7, "line"),
        ]);
        // Fresh beats at minute 8 keep the parts from standing still, so the line reads the round, not UNKNOWN.
        home.log(19, &beats_at(8).into_iter().chain(std::iter::once((8, json!({"beat": {"part": "line", "round": 3, "did": "went round"}})))).collect::<Vec<_>>());
        hold(&held).look(&home.0, at(8));
        let first = hold(&held).main_lines(&[], at(8)).unwrap().remove(0);
        assert!(first.contains("6 of 7 answered, 0 due, 2 skipped, 1 unanswered"), "{first}");
        assert!(!first.ends_with("): green"), "a round that skipped or left unanswered is not green: {first}");
    }

    /// danger: stuck: the front has no key, so every order is lost before the engine, and the page about it needs that key too
    #[test]
    fn a_front_that_can_not_sign_is_told_past_the_key_it_lacks() {
        use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign, hex_encode};
        let root = std::env::temp_dir().join(format!("fleetd-gates-stand-unsigned-{}", std::process::id()));
        let (dir, front, fab) = (root.join(fleetd_land::desk::DIR), root.join("_global/fleetd-front"), root.join("fab/_global"));
        [&dir, &front, &fab].iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        for name in ["toy", "toy2"] {
            let log = dir.join(format!("{name}.jsonl"));
            std::fs::write(&log, r#"{"seq":1,"at_ms":1,"event":{"beat":{"part":"behind","round":1,"did":"waits"}}}
"#).unwrap();
            std::fs::write(dir.join(format!("{name}.json")), json!({"log": log, "project": {
                "name": name, "url": "", "trunk": "t", "secrets": [], "types": [], "test": [], "parts": [], "tests": [], "door_core_ms": 1, "chosen_core_ms": 1
            }}).to_string()).unwrap();
        }
        std::fs::write(front.join("machine-keys.json"), json!({"keys": [{"pk_hex": hex_encode(&ed25519_public_key(&[7; 32])), "state": "current"}]}).to_string()).unwrap();
        std::fs::write(fab.join("settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "lead"}"#).unwrap();
        let (rows, pushed, gone) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(false)));
        let (to_rows, to_push, no_row, no_key) = (Arc::clone(&rows), Arc::clone(&pushed), Arc::clone(&gone), Arc::clone(&gone));
        let binds = Binds {
            tell: Arc::new(move |_: &str, t: &str, _: &str| if *hold(&no_row) { Err("the machine key does not read".into()) } else { hold(&to_rows).push(t.to_owned()); Ok(()) }),
            push: Arc::new(move |t: &str| { hold(&to_push).push(t.to_owned()); true }),
            seal: Some(Arc::new(move |t: &[u8]| if *hold(&no_key) { Err("agreement-key is not one ed25519 key".into()) } else { Ok(hex_encode(&ed25519_sign(&[7; 32], t))) })),
            ..binds_of(&root)
        };
        let mut watch = Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None);
        // All in one hour. The key is made anew between the second and the third look; then it is gone for good.
        for (n, lost) in (0_u32..).zip([false, true, false, true, true, true]) {
            *hold(&gone) = lost;
            watch.round(3_600.0 + 300.0 * f64::from(n)).unwrap();
            assert_eq!(hold(&pushed).len(), usize::from(n > 3), "after look {n}");
        }
        std::fs::remove_dir_all(&root).unwrap();
        let (rows, pushed) = (hold(&rows).clone(), hold(&pushed).clone());
        assert!(rows.len() == 2 && rows.iter().all(|r| r.contains("stands still") && !r.contains("can not sign")), "{rows:?}");
        assert!(pushed[0].contains("RED: the front can not sign") && pushed[0].contains("agreement-key is not one"), "{pushed:?}");
    }

    /// Writes `rows` into the home's `toy.jsonl` log and points `toy.json` at it, as a land log stands on disk.
    fn write_left_log(root: &Path, rows: Vec<Value>) {
        let dir = root.join(fleetd_land::desk::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("toy.jsonl");
        std::fs::write(&log, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        std::fs::write(dir.join("toy.json"), json!({"log": log, "project": {
            "name": "toy", "url": "", "trunk": "t", "secrets": [], "types": [], "test": [], "parts": [], "tests": [], "door_core_ms": 1, "chosen_core_ms": 1
        }}).to_string()).unwrap();
    }

    /// danger: stuck: a change waits for a reader, its author is gone, and nobody ever hears of it
    #[test]
    fn a_refused_change_that_nobody_takes_up_is_told_once() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-stand-left-{}", std::process::id()));
        let asked = |seq: u64, id: &str, c: char| json!({"seq": seq, "at_ms": 1, "event": {"asked": {"id": id, "project": "toy", "author": "ann", "author_family": "red", "tip": c.to_string().repeat(40), "base": "d".repeat(40), "asked_at_ms": 1, "read": null}}});
        let refused = |seq: u64, id: &str| json!({"seq": seq, "at_ms": 1, "event": {"refused": {"change": id, "author": "ann", "why": {"read_first": ["guard"]}}}});
        // The author of the second one came back.
        write_left_log(&root, vec![asked(1, "gone", 'a'), refused(2, "gone"), asked(3, "back", 'b'), refused(4, "back"), asked(5, "back", 'c')]);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&heard);
        let binds = Binds { tell: Arc::new(move |_: &str, t: &str, _: &str| { hold(&told).push(t.to_owned()); Ok(()) }), ..binds_of(&root) };
        let mut watch = Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None);
        // The author is told after an hour; the seat that lands, here nobody, an hour later. No store is here: all ring.
        for now in [3_000.0, 3_700.0, 3_800.0] {
            watch.round(now).unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
        let heard: Vec<String> = hold(&heard).iter().filter(|t| t.contains("RED in toy: ")).cloned().collect();
        assert!(heard.len() == 1 && heard[0].starts_with("[ACT] @ann ") && heard[0].contains("gone (") && heard[0].contains(" of ann was refused 61 min ago") && heard[0].contains("fleet land read aaaa"), "{heard:?}");
    }

    /// Writes one asked+refused pair for `lane` at `tip` into the home's desk dir, runs a round, and tells whether the tip
    /// was told of. `measured` names the checkout the round reads, when the test has one.
    fn rung_of(root: &Path, lane: &str, tip: &str, measured: Option<&Path>) -> bool {
        // Each tip has a log of its own: one written over at the same length reads as the one before it.
        let by = "ann (by hand, the name is not proved)";
        write_left_log(root, vec![
            json!({"seq": 1, "at_ms": 1000, "event": {"asked": {"id": lane, "project": "toy", "author": by, "author_family": "red", "tip": tip, "base": "d".repeat(40), "asked_at_ms": 1000, "read": null}}}),
            json!({"seq": 2, "at_ms": 1000, "event": {"refused": {"change": lane, "author": by, "why": {"read_first": ["guard"]}}}})]);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&heard);
        let binds = Binds { tell: Arc::new(move |_: &str, t: &str, _: &str| { hold(&told).push(t.to_owned()); Ok(()) }), ..binds_of(root) };
        let conf = Conf { measured: measured.map(|r| r.display().to_string()), ..Conf::read(&|_| None) };
        Watch::new(&Held::default(), &binds, &conf, None).round(6_000.0).unwrap();
        let heard = hold(&heard);
        heard.iter().any(|t| t.contains(&format!("({tip})")))
    }

    /// danger: reached-people: a lane its author gave up keeps ringing for a change nobody will land again
    #[test]
    fn a_tip_given_up_is_not_told_of_again_but_a_newer_tip_of_the_lane_is() {
        let home = Home::new("given-up");
        let root = std::fs::canonicalize(&home.0).unwrap();
        let (lane, old, newer) = ("lane/one-parts-cache-1223", "a".repeat(40), "b".repeat(40));
        let repo = root.join("repo");
        let common = repo.join(".git");
        std::fs::create_dir_all(&common).unwrap();
        std::fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        // The receipt as retire::file_superseded leaves it.
        let bucket = root.join("_global/worktree-retirement").join(fleetd_infra::crypto::sha256_hex(common.as_os_str().as_encoded_bytes()));
        let doc = json!({"schema": 1, "phase": "completed", "ts": fleetd_tasks::clock::iso(5_000.0), "disposition": "superseded", "seat": "ann", "successor": newer,
            "reason": "it cost 454 ms at the door", "refs": [],
            "snapshot": {"head": old, "branch": format!("refs/heads/{lane}"), "phantom": false, "common": common, "intent_directory": bucket}});
        std::fs::create_dir_all(bucket.join(&old)).unwrap();
        std::fs::write(bucket.join(&old).join(format!("completed-{}.json", "0".repeat(32))), format!("{doc}\n")).unwrap();
        assert!(rung_of(&root, lane, &old, None), "no checkout, so no receipt: it is told of");
        assert!(!rung_of(&root, lane, &old, Some(&repo)), "a tip its author gave up is told of");
        assert!(rung_of(&root, lane, &newer, Some(&repo)), "a newer tip of the lane is silent");
    }

    #[test]
    fn a_lane_of_an_ended_row_does_not_ring_and_an_open_or_absent_row_does() {
        let home = Home::new("row-ended");
        let root = std::fs::canonicalize(&home.0).unwrap();
        // The task record under the fleet home's _global, as `Tasks::row_strict` reads it.
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let rows = [
            json!({"id": "task/24551", "kind": "task", "state": "abandoned", "ev": "abandoned", "at": 1798107582.0, "by": "fleet-demotc-qwen-2"}),
            json!({"id": "task/24576", "kind": "task", "state": "done", "ev": "close", "at": 1798108763.0, "by": "fleet-demomc"}),
            json!({"id": "task/1234", "kind": "task", "state": "open", "ev": "add", "at": 1798100000.0, "by": "ann"}),
        ];
        std::fs::write(global.join("follow.jsonl"), rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        assert!(!rung_of(&root, "lane/helper-fleet-demotc-qwen-2-task-14551", &"a".repeat(40), None), "an abandoned row's lane does not ring");
        assert!(!rung_of(&root, "lane/neon-task-14576-foo", &"b".repeat(40), None), "a done row's lane does not ring");
        assert!(rung_of(&root, "lane/t1234-still-open", &"c".repeat(40), None), "an open row's lane rings");
        assert!(rung_of(&root, "lane/no-row-here", &"e".repeat(40), None), "a lane naming no row rings");
        assert!(rung_of(&root, "lane/task-14551-and-task-1234", &"f".repeat(40), None), "a lane naming an ended and an open row rings");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lane_of_an_ended_row_is_passed_over_once_and_a_lane_whose_row_cannot_be_read_still_rings() {
        let home = Home::new("row-ended-one-record");
        let root = std::fs::canonicalize(&home.0).unwrap();
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let asked = |seq: u64, id: &str, c: char| json!({"seq": seq, "at_ms": 1000, "event": {"asked": {"id": id, "project": "toy", "author": "ann", "author_family": "red", "tip": c.to_string().repeat(40), "base": "d".repeat(40), "asked_at_ms": 1000, "read": null}}});
        let refused = |seq: u64, id: &str| json!({"seq": seq, "at_ms": 1000, "event": {"refused": {"change": id, "author": "ann", "why": {"read_first": ["guard"]}}}});
        let ended = "lane/helper-fleet-demotc-qwen-2-task-14551";
        let open = "lane/task-1234-still-open";
        let heard = Arc::new(Mutex::new(Vec::new()));
        let tell = Arc::clone(&heard);
        let binds = Binds { tell: Arc::new(move |_: &str, t: &str, _: &str| { hold(&tell).push(t.to_owned()); Ok(()) }), ..binds_of(&root) };
        let mut watch = Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None);
        let rings = |tip: char| hold(&heard).iter().any(|t| t.contains(&tip.to_string().repeat(40)));
        // The record as it stands when the round reads it: the log is written first, for the round reads it after.
        let mut round = |rows: Vec<Value>, record: &str| {
            write_left_log(&root, rows);
            std::fs::write(global.join(fleetd_tasks::settings::FOLLOW_LEDGER_FILE), format!("{record}\n")).unwrap();
            watch.round(6_000.0).unwrap();
        };
        let abandoned = "{\"id\": \"task/24551\", \"kind\": \"task\", \"state\": \"abandoned\", \"ev\": \"abandoned\", \"at\": 1798107582.0, \"by\": \"fleet-demotc-qwen-2\"}";
        // Both lanes are judged in ONE tell: the ended one first, then the open one.
        let both = vec![asked(1, ended, 'a'), refused(2, ended), asked(3, open, 'b'), refused(4, open)];
        round(both.clone(), abandoned);
        assert!(!rings('a') && rings('b'), "one tell: an abandoned row's lane does not ring, an open row's does. Heard: {heard:?}");
        let told_once = hold(&heard).clone();
        // Judged again at the same moment: the same answer, and nothing new said.
        round(both, abandoned);
        assert!(hold(&heard).len() == told_once.len(), "the second tell says what the first did not: {heard:?}");
        round(vec![asked(1, ended, 'c'), refused(2, ended)], "{\"id\": \"task/24551\", \"kind\": \"task\", \"st");
        assert!(rings('c'), "a lane whose row cannot be read still rings");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// danger: reached-people: a lane of a closed row whose change was entered on purpose with `--because` rings as today.
    #[test]
    fn a_lane_of_an_ended_row_entered_on_purpose_rings() {
        let home = Home::new("row-ended-because");
        let root = std::fs::canonicalize(&home.0).unwrap();
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("follow.jsonl"), "{\"id\": \"task/24551\", \"kind\": \"task\", \"state\": \"abandoned\", \"ev\": \"abandoned\", \"at\": 1798107582.0, \"by\": \"fleet-demotc-qwen-2\"}\n").unwrap();
        let lane = "lane/helper-fleet-demotc-qwen-2-task-14551";
        write_left_log(&root, vec![
            json!({"seq": 1, "at_ms": 1000, "event": {"asked": {"id": lane, "project": "toy", "author": "ann", "author_family": "red", "tip": "a".repeat(40), "base": "d".repeat(40), "asked_at_ms": 1000, "read": null, "because": "asked for by the lead"}}}),
            json!({"seq": 2, "at_ms": 1000, "event": {"refused": {"change": lane, "author": "ann", "why": {"read_first": ["guard"]}}}})]);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&heard);
        let binds = Binds { tell: Arc::new(move |_: &str, t: &str, _: &str| { hold(&told).push(t.to_owned()); Ok(()) }), ..binds_of(&root) };
        let mut watch = Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None);
        for now in [3_000.0, 3_700.0, 3_800.0] {
            watch.round(now).unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();
        let heard: Vec<String> = hold(&heard).iter().filter(|t| t.contains("RED in toy: ")).cloned().collect();
        assert!(heard.len() == 1, "the entered-on-purpose lane rings once: {heard:?}");
    }

    #[test]
    fn land_watch_reads_only_what_is_new_and_caches_project_json() {
        // Use a clock past the 2 s racy-clean window relative to freshly created files (no sleep).
        let base_ms = (secs(SystemTime::now()) as u64 + 60) * 1_000;
        let at_base = |min: u64| s(base_ms + min * MIN);

        // One fresh estate and its own ~2 MiB log, looked at as the watch looks: steps 1 to 3, and the bytes they read.
        let once = |tag: &str| -> (Home, Held, u64, u64, u64, u64, String) {
            let home = Home::new(tag);
            let dir = home.0.join(fleetd_land::desk::DIR);
            let settings_path = dir.join("toy.json");
            let log_path = dir.join("toy.jsonl");
            // Pad toy.json to realistic ~16 KiB (live project settings json is 14-31 KiB) plus a non-project json sibling.
            let mut settings_doc: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
            let test_args: Vec<Value> = (0..500).map(|i| json!(format!("--arg-padding-entry-{i:04}-payload"))).collect();
            settings_doc["project"]["test"] = Value::Array(test_args);
            let settings_bytes = settings_doc.to_string();
            assert!(settings_bytes.len() > 12_000, "fixture project json must exceed 12 KiB, got {}", settings_bytes.len());
            std::fs::write(&settings_path, &settings_bytes).unwrap();
            std::fs::write(dir.join("toy.beats.json"), json!({"note": "x".repeat(8_192)}).to_string()).unwrap();

            let write_rows = |from: u64, rows: &[(u64, Value)]| {
                let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).unwrap();
                for (seq, (m, event)) in (from..).zip(rows) {
                    writeln!(file, "{}", json!({"seq": seq, "at_ms": base_ms + m * MIN, "event": event})).unwrap();
                }
            };

            // Build a ~2 MiB valid landing log.
            let mut rows = beats_at(0);
            rows.push(landed("lane/a", 'a', 'e', 1));
            rows.push(answered('a', 'e', "passed", 2));
            let pad = "p".repeat(1024);
            for i in 0..1_800u64 {
                rows.push(beat_of("behind", &pad, 3 + (i / 100)));
            }
            rows.extend(beats_at(24));
            write_rows(1, &rows);
            let log_len = std::fs::metadata(&log_path).unwrap().len();
            assert!(log_len > 1_800_000, "fixture log must exceed 1.8 MiB, got {log_len}");

            // The neighbours of a run: seventeen more logs than the watch cache's cap of 16 holds, read between ticks.
            let neighbours: Vec<PathBuf> = (0..17).map(|i| home.0.join(format!("neighbour-{i}.jsonl"))).collect();
            for path in &neighbours {
                std::fs::write(path, "").unwrap();
            }
            let push_neighbours = || {
                for path in &neighbours {
                    let _ = fleetd_land::heads::show_watch(path, &mut fleetd_land::heads::WatchShown::default(), base_ms, false, 0, None);
                }
            };

            let held = Held::default();
            // 1) The watch reads the log itself, whoever else has read it.
            hold(&held).look(&home.0, at_base(25));
            let still_reading = hold(&held).still(at_base(25));
            assert_eq!(still_reading.0, Some(true), "watch must see healthy beats: {still_reading:?}");
            let main_line = hold(&held).main_lines(&[], at_base(25)).unwrap();
            assert!(main_line[0].contains("main of toy is green at aaaaaaaaaaaa"), "{main_line:?}");

            // 2) Five warm unchanged ticks (spanning past OWES_MS = 10 min) must NOT re-read toy.json or toy.beats.json.
            let r1 = fleetd_infra::proc::thread_read_bytes().unwrap();
            for step in 0..5u64 {
                hold(&held).look(&home.0, at_base(26 + step * 3));
                push_neighbours();
            }
            let warm_unchanged_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r1);

            // 3) After ~500 KiB more, the next look reads what is new and not the log again.
            let next_seq = rows.len() as u64 + 1;
            let more: Vec<(u64, Value)> = (0..480u64).map(|i| beat_of("behind", &pad, 41 + (i / 100))).collect();
            write_rows(next_seq, &more);
            let added = std::fs::metadata(&log_path).unwrap().len() - log_len;
            push_neighbours();
            let r2 = fleetd_infra::proc::thread_read_bytes().unwrap();
            hold(&held).look(&home.0, at_base(47));
            let delta_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r2);
            (home, held, warm_unchanged_read, delta_read, added, log_len, settings_bytes)
        };

        let mut runs: Vec<(Home, Held, u64, u64, u64, u64, String)> = Vec::new();
        for tag in ["rchar-14093", "rchar-14093-b", "rchar-14093-c"] {
            runs.push(once(tag));
            let last = runs.last().unwrap();
            if last.2 < 32 * 1024 && last.3 < last.4 + 600 * 1024 {
                break;
            }
        }
        let best = runs.iter().enumerate().min_by_key(|(_, r)| r.2 + r.3).map(|(i, _)| i).unwrap();
        let (home, held, warm_unchanged_read, delta_read, added, log_len, settings_bytes) = runs.remove(best);
        assert!(
            warm_unchanged_read < 32 * 1024,
            "{} of up to three fresh logs, and 5 warm unchanged land-watch ticks read {warm_unchanged_read} B on the best (expected < 32 KiB; project json is {} B)",
            runs.len() + 1,
            settings_bytes.len()
        );
        assert!(delta_read < added + 600 * 1024 && delta_read < log_len, "land-watch tick read {delta_read} B for {added} B new in a log of {log_len} B");

        // 4) Invalidation: mutating toy.json must immediately surface the starts() refusal without waiting, in this same watch.
        let settings_path = home.0.join(fleetd_land::desk::DIR).join("toy.json");
        let broken = settings_bytes.replace("\"/x\"", "\"https://example.invalid/toy\"");
        std::fs::write(&settings_path, &broken).unwrap();
        hold(&held).look(&home.0, at_base(48));
        assert!(
            hold(&held).projects["toy"].refused.as_ref().is_some_and(|(_, why)| why.contains("no engine can start here")),
            "mutated toy.json must invalidate cached starts check"
        );
    }

    /// danger: stuck: landing speed regressions (ask to main, round duration, first red to out) had no alarm
    #[test]
    fn speed_regression_falsifiers_quiet_on_rounds_23_to_25_and_once_on_5x_slower_week() {
        let mk_watch = |home: &Home| {
            std::fs::create_dir_all(home.0.join("fab/_global")).unwrap();
            std::fs::write(home.0.join("fab/_global/settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "seat-e"}"#).unwrap();
            let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
            let keys: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
            let pushed: Arc<Mutex<Vec<String>>> = Arc::default();
            let (s_told, s_keys, s_push) = (Arc::clone(&told), Arc::clone(&keys), Arc::clone(&pushed));
            let binds = Binds {
                tell: Arc::new(move |seat, text, key| {
                    if key.starts_with("land-speed/") {
                        // A tell that dedupes by key, as the chat store does: a key already written is refused.
                        if !hold(&s_keys).insert(key.into()) {
                            return Err("KeyReused".into());
                        }
                        hold(&s_told).push((seat.into(), text.into(), key.into()));
                    }
                    Ok(())
                }),
                push: Arc::new(move |text| {
                    hold(&s_push).push(text.into());
                    true
                }),
                ..binds_of(&home.0)
            };
            (Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None), told, keys, pushed)
        };
        let write_ms = |home: &Home, from: u64, rows: &[(u64, Value)]| {
            let path = home.0.join(fleetd_land::desk::DIR).join("toy.jsonl");
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            for (seq, (at_ms, event)) in (from..).zip(rows) {
                writeln!(file, "{}", json!({"seq": seq, "at_ms": at_ms, "event": event})).unwrap();
            }
        };
        let beat_ms = |at_ms: u64, part: &str, round: u64, did: &str, ended: Option<(usize, usize)>| {
            let mut b = json!({"part": part, "round": round, "did": did});
            if let Some((a, b_ans)) = ended {
                b["ended"] = json!({"asked": a, "answered": b_ans});
            }
            (at_ms, json!({"beat": b}))
        };

        // 1) Falsifier A: rounds 1..25 ending with today's 23..25 (9.9, 6.3, 5.0 min) against a ~8.6 min week stay silent.
        let home_a = Home::new("speed-rounds-23-25");
        let (mut watch_a, told_a, _keys_a, push_a) = mk_watch(&home_a);
        let v1 = oid('a');
        let mut t = T;
        let mut rows_a = vec![
            beat_ms(t, "enter", 0, &format!("begins, built from {v1}"), None),
            beat_ms(t, "behind", 0, &format!("begins, built from {v1}"), None),
            beat_ms(t, "take_out", 0, &format!("begins, built from {v1}"), None),
        ];
        // 30 baseline rounds around 8.6 min across prior days, then rounds 20..25 matching kept log (7.5, 8.1, 5.2, 9.9, 6.3, 5.0).
        let mut rno = 1u64;
        for i in 0..30u64 {
            let dur_ms = if i % 2 == 0 { 8 * MIN + 36_000 } else { 8 * MIN + 48_000 };
            t += dur_ms;
            rows_a.push(beat_ms(t, "behind", rno, "head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: 100 passed, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red", Some((100, 100))));
            rno += 1;
        }
        for dur_s in [450u64, 485, 313, 596, 379, 300] {
            t += dur_s * 1_000;
            rows_a.push(beat_ms(t, "behind", rno, "head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: 100 passed, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red", Some((100, 100))));
            rno += 1;
        }
        rows_a.push(beat_ms(t, "enter", 1, "went round", None));
        rows_a.push(beat_ms(t, "take_out", 1, "went round", None));
        write_ms(&home_a, 1, &rows_a);
        for look in 0..3u64 {
            watch_a.round(s(t + (look + 1) * MIN)).unwrap();
        }
        let got_a = hold(&told_a).clone();
        assert!(got_a.is_empty(), "rounds 23..25 (9.9, 6.3, 5.0) must say nothing: {got_a:?}");
        assert!(hold(&push_a).is_empty(), "no phone push on speed watch");

        // 2) Falsifier B: a week's log with type check made 5x slower (1.0 min -> 5.0 min) under engine v2 emits ONE line
        // on look 2 (not look 1, not look 3) to engine owner seat-e with number, 7d baseline, since when, and v1 -> v2.
        let home_b = Home::new("speed-5x-week");
        let (mut watch_b, told_b, _keys_b, push_b) = mk_watch(&home_b);
        let v2 = oid('b');
        let mut rows_b = vec![
            beat_ms(T, "enter", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "behind", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "take_out", 0, &format!("begins, built from {v1}"), None),
        ];
        // 120 fast landings over 6 days (1.0 min each).
        for i in 0..120u64 {
            let ask_ms = T + (i + 1) * 70 * MIN;
            let land_ms = ask_ms + MIN;
            let lane = format!("lane/f{i}");
            let tip = format!("{:040x}", i + 100);
            rows_b.push((ask_ms, json!({"asked": {"id": lane, "project": "toy", "author": "ann", "author_family": "x", "tip": tip, "base": oid('c'), "asked_at_ms": ask_ms}})));
            rows_b.push((land_ms, json!({"landed": {"change": format!("lane/f{i}"), "author": "ann", "place": {"commit": tip, "tree": oid('d'), "parent": oid('c')}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": ask_ms, "waited": []}})));
        }
        let upgrade_ms = T + 121 * 70 * MIN;
        rows_b.push(beat_ms(upgrade_ms, "enter", 0, &format!("begins, built from {v2}"), None));
        rows_b.push(beat_ms(upgrade_ms, "behind", 0, &format!("begins, built from {v2}"), None));
        rows_b.push(beat_ms(upgrade_ms, "take_out", 0, &format!("begins, built from {v2}"), None));
        // 30 slow landings (5.0 min each = 5x slower type check).
        let mut last_b = upgrade_ms;
        for i in 0..30u64 {
            let ask_ms = upgrade_ms + (i + 1) * 10 * MIN;
            let land_ms = ask_ms + 5 * MIN;
            last_b = land_ms;
            let lane = format!("lane/s{i}");
            let tip = format!("{:040x}", i + 1000);
            rows_b.push((ask_ms, json!({"asked": {"id": lane, "project": "toy", "author": "ann", "author_family": "x", "tip": tip, "base": oid('c'), "asked_at_ms": ask_ms}})));
            rows_b.push((land_ms, json!({"landed": {"change": format!("lane/s{i}"), "author": "ann", "place": {"commit": tip, "tree": oid('d'), "parent": oid('c')}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": ask_ms, "waited": []}})));
        }
        rows_b.push(beat_ms(last_b, "enter", 1, "went round", None));
        rows_b.push(beat_ms(last_b, "behind", 1, "went round", None));
        rows_b.push(beat_ms(last_b, "take_out", 1, "went round", None));
        write_ms(&home_b, 1, &rows_b);

        watch_b.round(s(last_b + MIN)).unwrap();
        let got_b1 = hold(&told_b).clone();
        assert!(got_b1.is_empty(), "look 1 must stay silent (needs 2 looks in a row): {got_b1:?}");
        watch_b.round(s(last_b + 2 * MIN)).unwrap();
        let got_b2 = hold(&told_b).clone();
        assert_eq!(got_b2.len(), 1, "look 2 must emit exactly one line: {got_b2:?}");
        watch_b.round(s(last_b + 3 * MIN)).unwrap();
        let got_b3 = hold(&told_b).clone();
        assert_eq!(got_b3.len(), 1, "look 3 must not repeat the same regression: {got_b3:?}");
        let (seat, text, _) = &got_b3[0];
        assert_eq!(seat, "seat-e");
        assert!(!text.contains('\n'), "must be one line: {text}");
        assert!(text.contains("5.0 min") && text.contains("1.0 min"), "must name number and 7d baseline: {text}");
        assert!(text.contains("since "), "must name since when: {text}");
        assert!(text.contains(&v1[..12]) && text.contains(&v2[..12]), "must name engine version before and since: {text}");
        let got_push_b = hold(&push_b).clone();
        assert!(got_push_b.is_empty(), "no phone push (no page): {got_push_b:?}");

        // 3) First red to out: 20 fast take-outs (2.0 min) over 6 days then 10 slow take-outs (8.0 min, including
        // Landed(undo) immediately before TakenOut) emits ONE line on look 2, then clears on recovery.
        let home_c = Home::new("speed-red-to-out");
        let (mut watch_c, told_c, _keys_c, _) = mk_watch(&home_c);
        let mut rows_c = vec![
            beat_ms(T, "enter", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "behind", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "take_out", 0, &format!("begins, built from {v1}"), None),
        ];
        let mut tc = T + MIN;
        for i in 0..30u64 {
            let take_min = if i < 20 { 2 } else { 8 };
            let prev = format!("{:040x}", 2000 + i * 2);
            let bad = format!("{:040x}", 2000 + i * 2 + 1);
            let undo = format!("{:040x}", 2000 + i * 2 + 2);
            let test = json!(["p", "suite", format!("m::t{i}")]);
            let lane = format!("lane/bad{i}");
            rows_c.push((tc, json!({"landed": {"change": lane, "author": "ann", "place": {"commit": bad, "tree": oid('d'), "parent": prev}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": tc, "waited": []}})));
            let red_ms = tc + MIN;
            rows_c.push((red_ms, json!({"answered": {"check": {"test": test}, "place": {"commit": bad, "tree": oid('d'), "parent": prev}, "answer": "failed", "runner": "r", "job": "job_1", "started_ms": tc, "ended_ms": red_ms, "core_ms": 1}})));
            let out_ms = red_ms + take_min * MIN;
            rows_c.push((out_ms - 5, json!({"landed": {"change": format!("lane/bad{i}~2"), "author": "ann", "place": {"commit": undo, "tree": oid('d'), "parent": bad}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": out_ms - 5, "waited": [], "undoes": format!("lane/bad{i}")}})));
            rows_c.push((out_ms, json!({"taken_out": {"change": format!("lane/bad{i}"), "commit": undo, "because": {"test": test}}})));
            tc += if i < 20 { 6 * 60 * MIN } else { 30 * MIN };
        }
        rows_c.push(beat_ms(tc, "enter", 1, "went round", None));
        rows_c.push(beat_ms(tc, "behind", 1, "went round", None));
        rows_c.push(beat_ms(tc, "take_out", 1, "went round", None));
        write_ms(&home_c, 1, &rows_c);
        watch_c.round(s(tc + MIN)).unwrap();
        let got_c1 = hold(&told_c).clone();
        assert!(got_c1.is_empty(), "red-to-out look 1 must be silent: {got_c1:?}");
        watch_c.round(s(tc + 2 * MIN)).unwrap();
        let got_c2 = hold(&told_c).clone();
        assert_eq!(got_c2.len(), 1, "red-to-out look 2 must emit once: {got_c2:?}");
        assert!(got_c2[0].1.contains("first red to out 8.0 min (7d 2.0 min)"), "{}", got_c2[0].1);

        // 4) Fault 2 (same work): rounds slow to ~13.5 min (7d ~8.6) but the work is flat (1,249 core-s against the
        // week's 1,084, within a quarter) -> ONE line, "the tests took as long as ever, ..., so why the rounds take longer is not
        // known" + the engine versions. "the boxes are full" is out wholly: nothing here measures a wait for a box.
        let home_d = Home::new("speed-same-work");
        let (mut watch_d, told_d, _keys_d, _) = mk_watch(&home_d);
        let mut rows_d = vec![
            beat_ms(T, "enter", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "behind", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "take_out", 0, &format!("begins, built from {v1}"), None),
        ];
        let mut td = T;
        let mut rd = 1u64;
        let core = |s: u64| format!("head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: 100 passed, 0 failed, 0 not answered in {s} s of test time; 0 due, 0 late, 0 red");
        // 30 week rounds around 8.6 min at 1,084 core-s.
        for _ in 0..30u64 {
            td += 8 * MIN + 48_000;
            rows_d.push(beat_ms(td, "behind", rd, &core(1_084), Some((100, 100))));
            rd += 1;
        }
        // 10 recent rounds at ~13.5 min (1.57x) but 1,249 core-s: the same work, the boxes full.
        for _ in 0..10u64 {
            td += 13 * MIN + 30_000;
            rows_d.push(beat_ms(td, "behind", rd, &core(1_249), Some((100, 100))));
            rd += 1;
        }
        write_ms(&home_d, 1, &rows_d);
        watch_d.round(s(td + MIN)).unwrap();
        watch_d.round(s(td + 2 * MIN)).unwrap();
        let got_d = hold(&told_d).clone();
        assert_eq!(got_d.len(), 1, "same work must tell once: {got_d:?}");
        let text_d = &got_d[0].1;
        assert!(text_d.contains("the tests took as long as ever, each by its own clock, so why the rounds take longer is not known"), "{text_d}");
        assert!(!text_d.contains("the boxes are full"), "the boxes are full is out wholly: {text_d}");
        assert!(text_d.contains("engine "), "same work still names the engine versions: {text_d}");
        // Fault 1: a further look while the spell still stands must not re-tell the same line.
        watch_d.round(s(td + MIN)).unwrap();
        let got_d1 = hold(&told_d).clone();
        assert_eq!(got_d1.len(), 1, "a spell already told must not be re-told: {got_d1:?}");
        // Fault 1: a told spell comes again only once the metric has been well for a whole hour, and then under a key
        // of its own. Well rounds (7 min, under the 13.2 bar) turn the recent middle well at once, so the well clock
        // starts at the fifth look. The beats are written one before each look that reads it, a minute apart, so the
        // part never stands still; twelve of them span 72 minutes.
        // rows_d holds 43 lines written from seq 1, so the beats that follow go on from seq 44 with rounds after the
        // last one. Each beat is written before the look that reads it and a minute after the last one, so the part
        // never stands still and the round gap stays one, which is what folds a round. `rw` is the round number and
        // `seq` the line number: rows_d holds 43 lines, so the lines that follow start at 44.
        let mut rw = rd;
        let mut seq = 44u64;
        let mut tw = td + 8 * MIN;
        for _ in 0..12u64 {
            write_ms(&home_d, seq, &[beat_ms(tw, "behind", rw, &core(1_084), Some((100, 100)))]);
            seq += 1;
            rw += 1;
            watch_d.round(s(tw + MIN)).unwrap();
            tw += MIN;
        }
        let got_d2 = hold(&told_d).clone();
        assert_eq!(got_d2.len(), 1, "an hour of well looks alone must not tell: {got_d2:?}");
        // A later spell: six slow rounds again, then two looks a minute after the last of them, so the part is fresh.
        let mut ts = tw + 10 * MIN;
        let mut last = ts;
        for _ in 0..6u64 {
            write_ms(&home_d, seq, &[beat_ms(ts, "behind", rw, &core(1_249), Some((100, 100)))]);
            seq += 1;
            rw += 1;
            last = ts;
            ts += 13 * MIN + 30_000;
        }
        watch_d.round(s(last + MIN)).unwrap();
        watch_d.round(s(last + 2 * MIN)).unwrap();
        let got_d3 = hold(&told_d).clone();
        assert_eq!(got_d3.len(), 2, "a later spell after an hour well must be told again: {got_d3:?}");

        // 5) Fault 2 (work grown): the same slow rounds but the work grew by half (1,626 against 1,084) -> names the engine.
        let home_e = Home::new("speed-work-grown");
        let (mut watch_e, told_e, _keys_e, _) = mk_watch(&home_e);
        let v2e = oid('b');
        let mut rows_e = vec![
            beat_ms(T, "enter", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "behind", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "take_out", 0, &format!("begins, built from {v1}"), None),
        ];
        let mut te = T;
        let mut re = 1u64;
        for _ in 0..30u64 {
            te += 8 * MIN + 48_000;
            rows_e.push(beat_ms(te, "behind", re, &core(1_084), Some((100, 100))));
            re += 1;
        }
        rows_e.push(beat_ms(te, "enter", 0, &format!("begins, built from {v2e}"), None));
        rows_e.push(beat_ms(te, "behind", 0, &format!("begins, built from {v2e}"), None));
        rows_e.push(beat_ms(te, "take_out", 0, &format!("begins, built from {v2e}"), None));
        for _ in 0..10u64 {
            te += 13 * MIN + 30_000;
            rows_e.push(beat_ms(te, "behind", re, &core(1_626), Some((100, 100))));
            re += 1;
        }
        write_ms(&home_e, 1, &rows_e);
        watch_e.round(s(te + MIN)).unwrap();
        watch_e.round(s(te + 2 * MIN)).unwrap();
        let got_e = hold(&told_e).clone();
        assert_eq!(got_e.len(), 1, "work grown must tell once: {got_e:?}");
        let text_e = &got_e[0].1;
        assert!(text_e.contains(&v1[..12]) && text_e.contains(&v2e[..12]), "work grown must name the engine: {text_e}");
        assert!(!text_e.contains("the tests took as long as ever, each by its own clock"), "{text_e}");

        // 6) Both slow at once: round length and ask-to-main are both slow. One tail serves both; the ask-to-main
        //    number loses its engine versions. Red: each number must get its own tail, so ask-to-main keeps its versions.
        let home_f = Home::new("speed-both-slow");
        let (mut watch_f, told_f, _keys_f, _) = mk_watch(&home_f);
        let v2f = oid('b');
        let core = |s: u64| format!("head aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: 100 passed, 0 failed, 0 not answered in {s} core s; 0 due, 0 late, 0 red");
        let mut rows_f = vec![
            beat_ms(T, "enter", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "behind", 0, &format!("begins, built from {v1}"), None),
            beat_ms(T, "take_out", 0, &format!("begins, built from {v1}"), None),
        ];
        let mut tf = T;
        let mut rf = 1u64;
        // Week: 40 fast landings (1 min each), so the ask-to-main week median stays at the fast side.
        for i in 0..40u64 {
            let ask_ms = tf;
            let land_ms = ask_ms + MIN;
            tf = land_ms + MIN;
            let lane = format!("lane/w{i}");
            let tip = format!("{:040x}", 3000 + i);
            rows_f.push((ask_ms, json!({"asked": {"id": lane, "project": "toy", "author": "ann", "author_family": "x", "tip": tip, "base": oid('c'), "asked_at_ms": ask_ms}})));
            rows_f.push((land_ms, json!({"landed": {"change": lane, "author": "ann", "place": {"commit": tip, "tree": oid('d'), "parent": oid('c')}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": ask_ms, "waited": []}})));
        }
        // Week: 30 rounds at ~8.6 min (1084 core-s), consecutive so the round chain holds.
        for _ in 0..30u64 {
            tf += 8 * MIN + 36_000;
            rows_f.push(beat_ms(tf, "behind", rf, &core(1_084), Some((100, 100))));
            rf += 1;
        }
        // Version upgrade v1 -> v2. The "begins" beat resets the round chain, so recent rounds restart at 1.
        tf += 10 * MIN;
        rows_f.push(beat_ms(tf, "enter", 0, &format!("begins, built from {v2f}"), None));
        rows_f.push(beat_ms(tf, "behind", 0, &format!("begins, built from {v2f}"), None));
        rows_f.push(beat_ms(tf, "take_out", 0, &format!("begins, built from {v2f}"), None));
        rf = 1;
        // Recent: 30 slow landings (5 min each).
        for i in 0..30u64 {
            let ask_ms = tf;
            let land_ms = ask_ms + 5 * MIN;
            tf = land_ms + MIN;
            let lane = format!("lane/s{i}");
            let tip = format!("{:040x}", 4000 + i);
            rows_f.push((ask_ms, json!({"asked": {"id": lane, "project": "toy", "author": "ann", "author_family": "x", "tip": tip, "base": oid('c'), "asked_at_ms": ask_ms}})));
            rows_f.push((land_ms, json!({"landed": {"change": lane, "author": "ann", "place": {"commit": tip, "tree": oid('d'), "parent": oid('c')}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": ask_ms, "waited": []}})));
        }
        // Recent: 10 slow rounds at ~13.5 min (1249 core-s, flat work).
        for _ in 0..10u64 {
            tf += 13 * MIN + 30_000;
            rows_f.push(beat_ms(tf, "behind", rf, &core(1_249), Some((100, 100))));
            rf += 1;
        }
        write_ms(&home_f, 1, &rows_f);
        watch_f.round(s(tf + MIN)).unwrap();
        watch_f.round(s(tf + 2 * MIN)).unwrap();
        let got_f = hold(&told_f).clone();
        assert_eq!(got_f.len(), 1, "both slow must tell once: {got_f:?}");
        let text_f = &got_f[0].1;
        // Red: the ask-to-main number must keep its engine versions, not lose them to the round's "boxes are full" tail.
        assert!(text_f.contains(&v1[..12]) && text_f.contains(&v2f[..12]), "ask-to-main must name engine versions: {text_f}");
    }

    #[test]
    fn replay_12_25_notices_asks_each_lane_once_and_names_each_culprit() {
        let home = Home::new("lints-15309-replay");
        let held = Held::default();
        home.log(1, &beats());
        let st = std::cell::Cell::new((5u64, 1u64, 1u64));
        let land = |ch: &str, au: &str| {
            let (q, m, h) = st.get();
            let (p, c) = (format!("{:040x}", 0x1000 + h - 1), format!("{:040x}", 0x1000 + h));
            let pl = json!({"commit": c, "tree": oid('d'), "parent": p});
            home.log(q, &[
                (m + 1, json!({"landed": {"change": ch, "author": au, "place": pl, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}})),
                (m + 1, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": pl, "answer": "passed", "runner": "r", "job": "jt", "started_ms": T, "ended_ms": T + (m + 1) * MIN, "core_ms": 1}})),
            ]);
            st.set((q + 2, m + 1, h + 1));
            (c, p)
        };
        let lint = |c: &str, p: &str, ans: &str, j: &str| {
            let (q, m, h) = st.get();
            home.log(q, &[(m + 1, json!({"answered": {"check": "lints", "place": {"commit": c, "tree": oid('d'), "parent": p}, "answer": ans, "runner": "r", "job": j, "started_ms": T, "ended_ms": T + (m + 1) * MIN, "core_ms": 1}}))]);
            st.set((q + 1, m + 1, h));
        };
        let (h0, p0) = land("lane/base", "ann");
        lint(&h0, &p0, "passed", "jp");
        let (mut he, mut pe) = (String::new(), String::new());
        for (l, s) in [("lane/drop-tip", "bob"), ("lane/cred-pat", "cid"), ("lane/front-skill", "dan"), ("lane/room-box", "ann")] {
            (he, pe) = land(l, s);
        }
        lint(&he, &pe, "failed", "jr1");
        lint(&he, &pe, "failed", "jr2");

        let dp = |h: &str| json!({"count": 207, "lines": 1776, "head": h}).to_string();
        let sr = |n: usize, suf: &str| (0..n).map(|i| format!("  SETTING_NO_READER s.json: k_{i:02}: no production source under {suf}\n")).collect::<String>();
        let logs: Arc<HashMap<String, String>> = Arc::new(HashMap::from([
            ("jr2".into(), format!("FAIL reach: 1 finding(s)\n  UNREACHABLE a.rs:172: Foo\nexit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 0 warnings, checks/run 1\n", dp(&oid('a')))),
            ("jmid".into(), format!("FAIL store-placement: 1 finding(s)\n  STORE_UNLISTED .state/t.json: unlisted\nexit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 0 warnings, checks/run 1\n", dp(&oid('b')))),
            ("j723".into(), format!("FAIL state-census: 1 finding(s)\n  STATE_ORPHAN global:.state/f.jsonl: read at f.rs:12\nFAIL settings-readers: 58 finding(s)\n{}exit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 3 warnings, checks/run 1\n", sr(37, "tools"), dp(&oid('1')))),
            ("j821".into(), format!("FAIL settings-readers: 58 finding(s)\n{}exit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 3 warnings, checks/run 1\n", sr(39, "tools, plugins"), dp(&oid('2')))),
            ("j933".into(), format!("stage-fleetd: artifact-manifest.json names commit {}\nfront-starts-once: the front started and answered in 1.2 s, after 253.2 s of building\ncrates/a.rs:11:5: warning: unused\nawk: cmd. line:1: NR<=400{{print}} END{{if(NR>400)print ...\nawk: cmd. line:1: ^ syntax error\nexit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 1 warnings, checks/run 1\n", oid('3'), dp(&oid('3')))),
            ("j933b".into(), format!("stage-fleetd: artifact-manifest.json names commit {}\nfront-starts-once: the front started and answered in 1.0 s, after 210.0 s of building\nawk: cmd. line:1: NR<=400{{print}} END{{if(NR>400)print ...\nawk: cmd. line:1: ^ syntax error\nexit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 0 warnings, checks/run 1\n", oid('4'), dp(&oid('4')))),
            ("j1043".into(), format!("stage-fleetd: artifact-manifest.json names commit {}\nFAIL leak: 1 finding(s)\n  LEAK_ALLOW_STALE checks/leak-allow.json row 73: EMAIL a/git_attr.rs admits nothing\nexit status 1\nDEAD_PARTS\n{}\nmac-check-gate: PASS (total=127s)\nfront-starts-once 0, clippy 0, 0 warnings, checks/run 1, mac 0\n", oid('5'), dp(&oid('5')))),
            ("jfa".into(), format!("FAIL reach: 1 finding(s)\n  UNREACHABLE a.rs:172: Foo\nexit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 0 warnings, checks/run 1\n", dp(&oid('6')))),
            ("jfb".into(), format!("FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3606: unlisted\nexit status 1\nDEAD_PARTS\n{}\nfront-starts-once 0, clippy 0, 0 warnings, checks/run 1\n", dp(&oid('7')))),
        ]));
        let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| {
                if k.starts_with("land-lints/") { hold(&sink).push((s.to_owned(), k.to_owned(), t.to_owned())); }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let lr = Arc::clone(&logs);
        watch.log_of = Arc::new(move |j| lr.get(j).cloned());
        let drain = || std::mem::take(&mut *hold(&told));
        let seats = |r: &[(String, String, String)]| r.iter().map(|(s, ..)| s.clone()).collect::<Vec<_>>();
        let nm = || st.get().1 + 1;

        watch.round(at(nm())).unwrap();
        let r0 = drain();
        assert!(r0.iter().any(|(s, _, t)| s == "bob" && t.contains("lane/drop-tip")) && r0.iter().any(|(s, _, t)| s == "dan" && t.contains("lane/front-skill")), "{r0:?}");

        let (hm, pm) = land("lane/store-one", "eve");
        lint(&hm, &pm, "failed", "jmid");
        watch.round(at(nm())).unwrap();
        let rm = drain();
        assert_eq!(seats(&rm), ["eve"], "{rm:?}");
        assert!(rm[0].2.contains("lane/store-one") && !rm[0].2.contains("front-skill"), "{}", rm[0].2);

        let _ = land("lane/sr-check", "cid");
        let (h7, p7) = land("lane/fric-fix", "bob");
        lint(&h7, &p7, "failed", "j723");
        watch.round(at(nm())).unwrap();
        let r1 = drain();
        assert_eq!(seats(&r1), ["bob", "cid"], "{r1:?}");
        assert!(r1.iter().all(|(_, _, t)| !t.contains("front-skill")), "{r1:?}");

        let (h8, p8) = land("lane/innocent-821", "fay");
        lint(&h8, &p8, "failed", "j821");
        watch.round(at(nm())).unwrap();
        assert!(drain().is_empty(), "8:21 same truncated settings-readers asks nobody");

        let (h9, p9) = land("lane/awk-culprit", "gus");
        lint(&h9, &p9, "failed", "j933");
        watch.round(at(nm())).unwrap();
        let r3 = drain();
        assert_eq!(seats(&r3), ["gus"], "{r3:?}");
        assert!(r3[0].2.contains("lane/awk-culprit") && !r3[0].2.contains("front-skill"), "{}", r3[0].2);

        let (h9b, p9b) = land("lane/after-awk", "eve");
        lint(&h9b, &p9b, "failed", "j933b");
        watch.round(at(nm())).unwrap();
        assert!(drain().is_empty(), "same awk asks nobody again");

        let (h10, p10) = land("lane/upstream-trust", "hal");
        lint(&h10, &p10, "failed", "j1043");
        watch.round(at(nm())).unwrap();
        let r4 = drain();
        assert_eq!(seats(&r4), ["hal"], "{r4:?}");
        assert!(r4[0].2.contains("lane/upstream-trust") && !r4[0].2.contains("front-skill"), "{}", r4[0].2);
        let k10 = r4[0].1.clone();

        let mut cold = Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None);
        let lr2 = Arc::clone(&logs);
        cold.log_of = Arc::new(move |j| lr2.get(j).cloned());
        cold.round(at(nm() + 1)).unwrap();
        let rc = drain();
        assert_eq!((seats(&rc), rc[0].1.as_str()), (vec!["hal".into()], k10.as_str()), "{rc:?}");

        let (hok, pok) = land("lane/fix-leak", "hal");
        lint(&hok, &pok, "passed", "jok");
        watch.round(at(nm() + 2)).unwrap();
        assert!(drain().is_empty());
        let (hn, pn) = land("lane/new-culprit", "dan");
        lint(&hn, &pn, "failed", "j1043");
        lint(&hn, &pn, "failed", "j1043");
        watch.round(at(nm() + 3)).unwrap();
        let rn = drain();
        assert_eq!(seats(&rn), ["dan"], "{rn:?}");
        assert!(rn[0].2.contains("lane/new-culprit"), "{}", rn[0].2);

        let (ha, pa) = land("lane/finding-a", "ivy");
        lint(&ha, &pa, "failed", "jfa");
        watch.round(at(nm() + 4)).unwrap();
        let ra = drain();
        assert_eq!(seats(&ra), ["ivy"], "{ra:?}");
        assert!(ra[0].2.contains("[ACT] @ivy UNREACHABLE a.rs:172: the check behind main of toy is red since"), "{}", ra[0].2);
        let (hb, pb) = land("lane/finding-b", "kim");
        lint(&hb, &pb, "failed", "jfb");
        watch.round(at(nm() + 5)).unwrap();
        let rb = drain();
        assert_eq!(seats(&rb), ["kim"], "{rb:?}");
        assert!(rb[0].2.contains("[ACT] @kim STORE_UNDECLARED lanefill.rs:3606: the check behind main of toy is red since"), "{}", rb[0].2);
        assert!(!rb[0].2.contains("UNREACHABLE"), "{}", rb[0].2);
    }

    /// danger: refusal: apart_ms WAIT beat must keep land-still green and appear in `fleet q main` without reading as a standstill
    #[test]
    fn apart_ms_wait_beat_is_healthy_in_land_still_and_shown_in_q_main() {
        let home = Home::new("apart-wait");
        let h1 = "1111111111111111111111111111111111111111";
        let h2 = "2222222222222222222222222222222222222222";
        let p0 = "0000000000000000000000000000000000000001";
        let wait_beat = fleetd_land::behind::say_wait(T + 30 * MIN);
        let beat = |m: u64, part: &str, did: &str, ended: Option<Value>| {
            let mut b = json!({"part": part, "round": m, "did": did});
            if let Some(e) = ended {
                b["ended"] = e;
            }
            (m, json!({"beat": b}))
        };
        let land = |m: u64, c: &str, p: &str, name: &str| {
            (m, json!({"landed": {"change": name, "author": "ann", "place": {"commit": c, "tree": c, "parent": p}, "touched": {"paths": ["a.rs"], "parts": ["app"], "dangers": []}, "chosen": [], "asked_at_ms": T + m * MIN, "waited": []}}))
        };
        home.log(1, &[
            land(0, h1, p0, "lane/one"),
            (0, json!({"listed": {"place": {"commit": h1, "tree": h1, "parent": p0}, "reads": [[["app", "s", "t1"], "d1"]], "guards": [], "gone": []}})),
            (0, json!({"answered": {"check": {"test": ["app", "s", "t1"]}, "place": {"commit": h1, "tree": h1, "parent": p0}, "answer": "passed", "inputs": "d1", "runner": "b1", "job": "j1", "started_ms": T, "ended_ms": T, "core_ms": 1}})),
            beat(1, "behind", &format!("head {h1}: 1 passed, 0 failed, 0 not answered in 0 core s; 0 due, 0 late, 0 red"), Some(json!({"asked": 1, "answered": 1}))),
            land(2, h2, h1, "lane/two"),
            beat(2, "behind", &wait_beat, None),
            beat(15, "enter", "changes can come in", None),
            beat(15, "take_out", "0 open reds", None),
            beat(15, "behind", &wait_beat, None),
        ]);
        let mut stands = Stands::default();
        let now = s(T + 16 * MIN);
        stands.look(&home.0, now);
        let (ok, why) = stands.still(now);
        assert_eq!(ok, Some(true), "apart_ms pause must not trip land-still: {why}");
        let lines = stands.main_lines(&[], now).unwrap();
        let joined = lines.join("\n");
        assert!(joined.contains("main of toy is green at 222222222222"), "{joined}");
        assert!(joined.contains("next round at the earliest "), "{joined}");
        assert!(joined.contains("nothing is red"), "{joined}");
        assert!(!joined.contains("UNKNOWN") && !joined.contains("stands still"), "{joined}");
    }

    /// The notice must print the first compiler warnings and never `DEAD_PARTS`.
    #[test]
    fn warnings_only_red_check_prints_first_warnings_and_never_dead_parts_json() {
        let header = concat!(
            "fabd-node: warm target slot 6 leased\n",
            "   Compiling fleetd-console v0.1.9 (/tmp/fab-sccache/src/rust/crates/fleetd-console)\n",
            "    Finished `dev` profile [unoptimized] target(s) in 3m 12s\n",
            "stage-fleetd: artifact-manifest.json names commit eeca963c85847e8f77759b78982c7e4ea1745b30\n",
            "front-starts-once: the front started and answered in 0.8 s, after 193.3 s of building\n",
        );
        let dead_parts = json!({
            "count": 206,
            "lines": 1429,
            "head": "eeca963c85847e8f77759b78982c7e4ea1745b30",
            "largest": [],
        })
        .to_string();
        let footer = |n: usize| {
            format!(
                "DEAD_PARTS {dead_parts}\n\
                 mac-check-gate: PASS (aarch64-apple-darwin=122s x86_64-apple-darwin=122s, total=122s)\n\
                 front-starts-once 0, clippy 0, {n} warnings, checks/run 0, mac 0\n\
                 fabd-node: link slots: 23 links waited 0.1 s\n"
            )
        };
        let first_21: Vec<String> = (1..=21)
            .map(|i| format!("crates/fleetd-console/tests/t{i:02}.rs:{i}:5: warning: unused import: `std::fs`"))
            .collect();
        let last_2 = [
            "crates/fleetd-hooks/tests/p1_ts_hook_guards.rs:313:4: warning: function `gh_api_world` is never used".to_owned(),
            "crates/fleetd-seats/tests/mood_blocker_owned_by_its_own_row_13992c.rs:284:40: warning: very complex type used. Consider factoring parts into `type` definitions".to_owned(),
        ];
        let log_21 = format!("{header}{}\n{}", first_21.join("\n"), footer(21));
        let log_23 = format!("{header}{}\n{}\n{}", first_21.join("\n"), last_2.join("\n"), footer(23));

        let parsed = parse_findings(&log_23);
        assert_eq!(parsed.findings.len(), 23, "all 23 warnings must be parsed as normalized findings: {:?}", parsed.findings);
        assert!(parsed.findings[0].display[0].contains("t01.rs:1:5: warning:"), "{:?}", parsed.findings[0]);
        assert!(parsed.findings[22].display[0].contains("mood_blocker_owned_by_its_own_row_13992c.rs:284:40: warning:"), "{:?}", parsed.findings[22]);
        assert!(parsed.findings.iter().all(|f| !f.display.iter().any(|l| l.contains("DEAD_PARTS"))), "{:?}", parsed.findings);

        let home = Home::new("lints-warnings-only-1226");
        let held = Held::default();
        let lint = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        let land_by = |id: &str, author: &str, c: char, parent: char, min: u64| {
            let mut row = landed(id, c, parent, min);
            row.1["landed"]["author"] = json!(author);
            row
        };
        home.log(1, &beats());
        home.log(5, &[
            land_by("lane/base", "ann", 'a', 'e', 1), answered('a', 'e', "passed", 2), lint('a', 'e', "passed", "job_ok", 2),
            land_by("lane/console-warn", "seat-a", 'b', 'a', 3), answered('b', 'a', "passed", 4),
            lint('b', 'a', "failed", "job_w21a", 4), lint('b', 'a', "failed", "job_w21", 5),
        ]);
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |seat: &str, text: &str, key: &str| {
                if key.starts_with("land-lints/") {
                    hold(&sink).push((seat.to_owned(), text.to_owned()));
                }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let logs = Arc::new(HashMap::from([("job_w21".to_owned(), log_21), ("job_w23".to_owned(), log_23)]));
        let lr = Arc::clone(&logs);
        watch.log_of = Arc::new(move |j| lr.get(j).cloned());

        watch.round(at(6)).unwrap();
        let r1 = std::mem::take(&mut *hold(&told));
        assert_eq!(r1.len(), 1, "{r1:?}");
        assert_eq!(r1[0].0, "seat-a");
        assert!(r1[0].1.contains("t01.rs:1:5: warning:") && r1[0].1.contains("t12.rs:12:5: warning:"), "must print the first warnings: {}", r1[0].1);
        assert!(r1[0].1.contains("(+19 more): the check behind main"), "first line must cap lead finding names within 120 chars: {}", r1[0].1);
        assert!(!r1[0].1.contains("t13.rs:13:5: warning:") && !r1[0].1.contains("DEAD_PARTS"), "must cap at first TOLD_LINES and never print DEAD_PARTS: {}", r1[0].1);
        let q_main_line = hold(&held).main_lines(&[], at(6)).unwrap().remove(0);
        assert!(q_main_line.starts_with("main of toy is RED since ") && q_main_line.contains("(+19 more): the check behind main") && !q_main_line.contains("t03.rs") && !q_main_line.contains("warning:"), "{q_main_line}");

        // A second lane adds 2 warnings at the end: only its author hears the 2 new warnings, never DEAD_PARTS.
        home.log(12, &[
            land_by("lane/two-more", "seat-b", 'c', 'b', 7), answered('c', 'b', "passed", 8), lint('c', 'b', "failed", "job_w23", 8),
        ]);
        watch.round(at(9)).unwrap();
        let r2 = std::mem::take(&mut *hold(&told));
        assert_eq!(r2.len(), 1, "{r2:?}");
        assert_eq!(r2[0].0, "seat-b");
        assert!(r2[0].1.contains("gh_api_world") && r2[0].1.contains("very complex type"), "{}", r2[0].1);
        assert!(!r2[0].1.contains("DEAD_PARTS") && !r2[0].1.contains("t01.rs"), "{}", r2[0].1);
    }

    #[test]
    fn finding_name_cuts_raw_text_braces_and_caps_lead_at_120_chars() {
        let blob = "x".repeat(4_000);
        let named_json = format!("CUSTOM_JSON {}", json!({"count": 206, "blob": &blob}));
        let bare_json = json!({"raw": true, "blob": &blob}).to_string();
        let long_warn = "crates/fleetd-seats/tests/mood_blocker_owned_by_its_own_row_13992c.rs:284:40: warning: very complex type used. Consider factoring parts into `type` definitions";

        let parsed_named = parse_findings(&format!("{named_json}\n"));
        let n1 = finding_name(&parsed_named.findings[0]);
        assert_eq!(n1, "CUSTOM_JSON", "must cut before brace and raw JSON: {n1}");

        let parsed_bare = parse_findings(&format!("{bare_json}\n"));
        let n2 = finding_name(&parsed_bare.findings[0]);
        assert!(!n2.contains('{') && !n2.contains('}') && n2.chars().count() <= 120, "raw JSON must never leak: {n2}");

        let parsed_warn = parse_findings(&format!("{long_warn}\n"));
        let n3 = finding_name(&parsed_warn.findings[0]);
        assert_eq!(n3, "crates/fleetd-seats/tests/mood_blocker_owned_by_its_own_row_13992c.rs:284:40", "warning finding must keep file:line only: {n3}");

        let parsed_rule = parse_findings("FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3606: unlisted raw details\n");
        assert_eq!(finding_name(&parsed_rule.findings[0]), "STORE_UNDECLARED lanefill.rs:3606");

        let parsed_sum = parse_findings("warning: mycrate (lib) generated 1 warning (run `cargo fix --lib -p mycrate` to apply 1 suggestion)\n");
        assert!(parsed_sum.findings.is_empty(), "cargo's generated-N sum is no finding: {:?}", parsed_sum.findings);
        let parsed_second = parse_findings("crates/mycrate/src/x.rs:10:5: warning: unused variable: `asker`\nwarning: unused variable: `asker`\n");
        assert_eq!(parsed_second.findings.len(), 1, "the placeless second print stands no finding of its own: {:?}", parsed_second.findings);
        assert_eq!(finding_name(&parsed_second.findings[0]), "crates/mycrate/src/x.rs:10:5", "the placed one is the finding: {:?}", parsed_second.findings);
        // A placeless warning whose words no placed line carries stands its own finding: only a second print of the
        // SAME warning is dropped, never a different one that happens to lack a place (fleet-demozb-claude-32's read-first).
        let parsed_different = parse_findings("crates/mycrate/src/x.rs:10:5: warning: unused variable: `asker`\nwarning: unused manifest key: mycrate.lints\n");
        assert_eq!(parsed_different.findings.len(), 2, "a placeless warning of different words stands its own finding, it is not another warning's second print: {:?}", parsed_different.findings);

        let parsed_long = parse_findings(&format!("{}\n{}\n", "A".repeat(200), "B".repeat(200)));
        let lead_long = lead_finding_names(&parsed_long.findings);
        assert!(lead_long.chars().count() <= 120 && lead_long.ends_with(" (+1 more)"), "lead must be <= 120 chars: len={} {lead_long}", lead_long.chars().count());

        let five_warns: Vec<String> = (1..=5)
            .map(|i| format!("crates/fleetd-seats/tests/very_long_warning_module_name_{i:02}.rs:{i}:40: warning: very complex type used here"))
            .collect();
        let parsed_warns = parse_findings(&five_warns.join("\n"));
        let lead_warns = lead_finding_names(&parsed_warns.findings);
        assert!(lead_warns.chars().count() <= 120, "lead over long warnings must be <= 120 chars: len={} {lead_warns}", lead_warns.chars().count());
        assert!(!lead_warns.contains("warning:"), "lead must never include raw warning text: {lead_warns}");

        let leg_log = format!("Diff in src/journal.rs:3956:\n{}
    Checking cfg-if v1.0.4
{}
{}
LEG clippy ended 0 after 68 s
{}
{}
",
            "LEG fmt ended 1 after 9 s",
            "uv-version rc=0 start=2026-12-26T18:24:44Z end=2026-12-26T18:24:45Z",
            "py-sync rc=0 start=2026-12-26T18:24:47Z end=2026-12-26T18:24:48Z",
            "SDK-GATE-END-UTC 2026-12-26T18:30:31Z OVERALL=0 COULD-NOT-LOOK=0",
            "front-starts-once 0, clippy 0, 0 warnings, checks/run 0, mac 0");
        let parsed_leg = parse_findings(&leg_log);
        assert_eq!(parsed_leg.findings.len(), 1, "only the piece whose own line ended other than 0 is named: {:?}", parsed_leg.findings);
        assert_eq!(finding_name(&parsed_leg.findings[0]), "fmt", "the lead must say fmt: {}", lead_finding_names(&parsed_leg.findings));
        assert!(parsed_leg.findings.iter().all(names_a_finding), "a named piece names: {:?}", parsed_leg.findings);
        let leg_all_green = leg_log.replace("LEG fmt ended 1 after 9 s", "LEG fmt ended 0 after 9 s");
        let parsed_green = parse_findings(&leg_all_green);
        assert_eq!(parsed_green.findings.len(), 1, "an all-zero leg log names one nopiece: {:?}", parsed_green.findings);
        assert_eq!(parsed_green.findings[0].key, "nopiece", "an all-zero leg log names no piece: {:?}", parsed_green.findings[0]);
        assert!(lead_finding_names(&parsed_green.findings).is_empty(), "nopiece must not stand up as a name");

        // End-to-end check on Watch + main_lines with a 4,000-char JSON line.
        let home = Home::new("lints-15368-cap");
        let held = Held::default();
        let lint = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        home.log(1, &beats());
        home.log(5, &[
            landed("lane/a", 'a', 'e', 1), answered('a', 'e', "passed", 2), lint('a', 'e', "passed", "job_ok", 2),
            landed("lane/b", 'b', 'a', 3), answered('b', 'a', "passed", 4),
            lint('b', 'a', "failed", "job_j1", 4), lint('b', 'a', "failed", "job_j2", 5),
        ]);
        let told: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |_: &str, text: &str, key: &str| {
                if key.starts_with("land-lints/") {
                    hold(&sink).push(text.to_owned());
                }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let log_body = format!("{named_json}\n");
        watch.log_of = Arc::new(move |_| Some(log_body.clone()));
        watch.round(at(6)).unwrap();

        let q_main_line = hold(&held).main_lines(&[], at(6)).unwrap().remove(0);
        assert!(q_main_line.starts_with("main of toy is RED since "), "q main line must start with 'main ': {q_main_line}");
        assert!(q_main_line.contains("CUSTOM_JSON: the check behind main is RED since"), "{q_main_line}");
        assert!(!q_main_line.contains('{') && q_main_line.len() < 400, "q main line must not carry raw JSON: {q_main_line}");

        let rows = hold(&told).clone();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let notice_first = rows[0].lines().next().unwrap_or("");
        assert!(notice_first.contains("[ACT] @ann CUSTOM_JSON: the check behind main of toy is red since"), "{notice_first}");
        assert!(!notice_first.contains('{'), "notice line 1 must not carry raw JSON: {notice_first}");
    }

    #[test]
    fn one_failure_tells_once_with_its_clause_and_a_second_failure_tells_nothing_more() {
        let home = Home::new("lints-17655");
        let held = Held::default();

        home.log(1, &beats());
        let st = std::cell::Cell::new((5u64, 1u64, 1u64));
        let land = |ch: &str, au: &str| {
            let (q, m, h) = st.get();
            let (p, c) = (format!("{:040x}", 0x1000 + h - 1), format!("{:040x}", 0x1000 + h));
            let pl = json!({"commit": c, "tree": oid('d'), "parent": p});
            home.log(q, &[
                (m + 1, json!({"landed": {"change": ch, "author": au, "place": pl, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}})),
                (m + 1, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": pl, "answer": "passed", "runner": "r", "job": "jt", "started_ms": T, "ended_ms": T + (m + 1) * MIN, "core_ms": 1}})),
            ]);
            st.set((q + 2, m + 1, h + 1));
            (c, p)
        };
        let lint = |c: &str, p: &str, ans: &str, j: &str| {
            let (q, m, h) = st.get();
            home.log(q, &[(m + 1, json!({"answered": {"check": "lints", "place": {"commit": c, "tree": oid('d'), "parent": p}, "answer": ans, "runner": "r", "job": j, "started_ms": T, "ended_ms": T + (m + 1) * MIN, "core_ms": 1}}))]);
            st.set((q + 1, m + 1, h));
        };
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| {
                if k.starts_with("land-lints/") { hold(&sink).push((s.to_owned(), t.to_owned())); }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let body = "FAIL reach: 1 finding(s)\n  UNREACHABLE a.rs:172: Foo\nexit status 1\n".to_owned();
        watch.log_of = Arc::new(move |_| Some(body.clone()));
        let drain = || std::mem::take(&mut *hold(&told));
        let nm = || st.get().1 + 1;
        // A beat written once at the start stands still after eight minutes (SILENT_MS), so the parts go round each
        // time; the rows take the next free numbers, or they would collide with the landings' own.
        let mut round = |m: u64| {
            let (q, mm, h) = st.get();
            home.log(q, &beats_at(m));
            st.set((q + 3, mm, h));
            watch.round(at(m)).unwrap();
        };

        let (h0, p0) = land("lane/base", "ann");
        lint(&h0, &p0, "passed", "jp");
        let (hb, pb) = land("lane/b", "bob");

        // One failed answer: a red at once, and the row says one box so far while the second is out.
        lint(&hb, &pb, "failed", "jone");
        round(nm());
        let r1 = drain();
        assert_eq!(r1.len(), 1, "{r1:?}");
        assert!(r1[0].1.contains("one box so far; a second one is asked, and if it passes there, fleet q main of toy is green again and nothing is owed"), "{}", r1[0].1);

        // The second box fails too: the same red, told no more.
        lint(&hb, &pb, "failed", "jtwo");
        round(nm());
        assert!(drain().is_empty(), "one red must not ring twice because two answers came");
        let line = hold(&held).main_lines(&[], at(nm())).unwrap().remove(0);
        assert!(line.contains("the check behind main is RED since"), "{line}");

        // A pass on the same head ends the red: `fleet q main` says green again, and nothing is told.
        lint(&hb, &pb, "passed", "jthree");
        round(nm());
        assert!(drain().is_empty(), "a pass on the same head owes no row");
        let line = hold(&held).main_lines(&[], at(nm())).unwrap().remove(0);
        assert!(line.starts_with("main of toy is green at "), "{line}");
        assert!(!line.contains("the check behind main is RED"), "{line}");
    }

    #[test]
    fn a_log_that_names_no_finding_says_the_job_is_red_instead_of_its_scraps() {
        // The scraps of a sibling project's fmt diff name nothing: a boolean, a policy word, a closing paren.
        let scraps = "             false,\n             \"strict_sender_order (policy key 16) requires app_root_version v7\",\n         ),\n";
        let parsed_scraps = parse_findings(scraps);
        assert!(!parsed_scraps.findings.is_empty() && parsed_scraps.findings.iter().all(|f| !names_a_finding(f)), "scraps must name nothing: {:?}", parsed_scraps.findings);
        assert!(names_a_finding(&parse_findings("FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3606: unlisted\n").findings[0]), "a rule name names");
        assert!(names_a_finding(&parse_findings("crates/x/tests/t.rs:12:5: warning: unused\n").findings[0]), "a file:line names");
        assert!(names_a_finding(&parse_findings("test m::it_holds ... FAILED\n").findings[0]), "a test name names");

        let home = Home::new("lints-15368-scraps");
        let held = Held::default();
        let lint = |c: char, parent: char, answer: &str, job: &str, min: u64| {
            let mut row = answered(c, parent, answer, min);
            row.1["answered"]["check"] = json!("lints");
            row.1["answered"]["job"] = json!(job);
            row
        };
        home.log(1, &beats());
        home.log(5, &[
            landed("lane/a", 'a', 'e', 1), answered('a', 'e', "passed", 2), lint('a', 'e', "passed", "job_ok", 2),
            landed("lane/b", 'b', 'a', 3), answered('b', 'a', "passed", 4),
            lint('b', 'a', "failed", "job_s1", 5), lint('b', 'a', "failed", "job_s2", 6),
        ]);
        let told: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |_: &str, text: &str, key: &str| {
                if key.starts_with("land-lints/") {
                    hold(&sink).push(text.to_owned());
                }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let scraps_log = scraps.to_owned();
        watch.log_of = Arc::new(move |_| Some(scraps_log.clone()));
        watch.round(at(7)).unwrap();

        let first = hold(&held).main_lines(&[], at(7)).unwrap().remove(0);
        assert!(first.starts_with("main of toy is RED since "), "q main line must start with 'main ': {first}");
        assert!(first.contains("job job_s2 is red, its log names no finding: the check behind main is RED since"), "{first}");
        assert!(!first.contains("false") && !first.contains("strict_sender_order"), "the scraps must never stand as a name: {first}");

        let rows = hold(&told).clone();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let notice_first = rows[0].lines().next().unwrap_or("");
        assert!(notice_first.contains("[ACT] @ann job job_s2 is red, its log names no finding: the check behind main of toy is red since"), "{notice_first}");
        assert!(!notice_first.contains("strict_sender_order"), "the notice must never stand scraps up as a name: {notice_first}");
    }

    #[test]
    fn blame_asks_only_the_blamed_author_and_dedups_same_first_red() {
        let home = Home::new("lints-15390-blame");
        let work = home.0.join(fleetd_land::desk::DIR).join("toy");
        std::fs::create_dir_all(&work).unwrap();
        let git = |args: &[&str]| git_in(&work, args);
        let put = |rel: &str, body: &str| {
            let p = work.join(rel);
            if let Some(d) = p.parent() { std::fs::create_dir_all(d).unwrap(); }
            std::fs::write(p, body).unwrap();
        };
        git(&["init", "-b", "main"]);
        let pad: String = (1..=5977).map(|i| format!("// {i}\n")).collect();
        let lib_old = format!("{pad}Some(f) => {{\n    let b = dir()\n        .and_then(|g| load(&g))\n        .map_or_else(|_| def().stop, |s| s.stop);\n    f.run(&e, wait(b))\n}}\n");
        let lib_new = format!("{pad}Some(f) => {{\n    let b = dir()\n        .and_then(|g| load(&g))\n        .map_or_else(|_| def(), |s| s);\n    f.run(&e, wait(b.stop + b.active))\n}}\n");
        put("rust/crates/fleetd-front/src/lib.rs", &lib_old);
        put("rust/crates/fleetd-gates/src/lanefill.rs", "fn k() {\n    let a = 1;\n    let b = 2;\n}\n");
        put("rust/crates/fleetd-gates/src/old_only.rs", "fn o() {\n    let a = 1;\n    let b = 2;\n}\n");
        put("u.txt", "0\n");
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let merge = |br: &str, fs: &[(&str, &str)]| -> (String, String) {
            let p = git(&["rev-parse", "HEAD"]);
            git(&["checkout", "-b", br]);
            for (r, b) in fs { put(r, b); }
            git(&["add", "."]);
            git(&["commit", "-m", br]);
            git(&["checkout", "main"]);
            git(&["merge", "--no-ff", br, "-m", &format!("land {br}")]);
            (git(&["rev-parse", "HEAD"]), p)
        };
        let held = Held::default();
        home.log(1, &beats());
        let st = std::cell::Cell::new((5u64, 1u64));
        let land = |ch: &str, au: &str, c: &str, p: &str| {
            let (q, m) = st.get();
            let pl = json!({"commit": c, "tree": oid('d'), "parent": p});
            home.log(q, &[
                (m + 1, json!({"landed": {"change": ch, "author": au, "place": pl, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}})),
                (m + 1, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": pl, "answer": "passed", "runner": "r", "job": "jt", "started_ms": T, "ended_ms": T + (m + 1) * MIN, "core_ms": 1}})),
            ]);
            st.set((q + 2, m + 1));
        };
        let lint = |c: &str, p: &str, ans: &str, j: &str| {
            let (q, m) = st.get();
            home.log(q, &[(m + 1, json!({"answered": {"check": "lints", "place": {"commit": c, "tree": oid('d'), "parent": p}, "answer": ans, "runner": "r", "job": j, "started_ms": T, "ended_ms": T + (m + 1) * MIN, "core_ms": 1}}))]);
            st.set((q + 1, m + 1));
        };
        land("lane/base", "ann", &base, &oid('a'));
        lint(&base, &oid('a'), "passed", "j0");

        let (h1, p1) = merge("lane/u1", &[("u.txt", "1\n")]); land("lane/u1", "ann", &h1, &p1);
        let (h2, p2) = merge("lane/drain", &[("rust/crates/fleetd-front/src/lib.rs", &lib_new)]); land("lane/drain", "bob", &h2, &p2);
        let (h3, p3) = merge("lane/u2", &[("u.txt", "2\n")]); land("lane/u2", "cid", &h3, &p3);
        let (h4, p4) = merge("lane/u3", &[("u.txt", "3\n")]); land("lane/u3", "dan", &h4, &p4);
        lint(&h4, &p4, "failed", "j1a");
        lint(&h4, &p4, "failed", "j1");
        let w = "crates/fleetd-front/src/lib.rs:5979:38: warning: unused \"map closure\" when calling `Result::map_or_else` value\nfront-starts-once 0, clippy 0, 1 warnings, checks/run 0, mac 0\n";
        let logs: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::from([("j1".into(), w.into())])));
        let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| { if k.starts_with("land-lints/") { hold(&sink).push((s.into(), k.into(), t.into())); } Ok(()) }),
            ..binds_of(&home.0)
        };
        std::fs::create_dir_all(home.0.join("fab/_global")).unwrap();
        std::fs::write(home.0.join("fab/_global/settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "lead"}"#).unwrap();
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let lr = Arc::clone(&logs);
        watch.log_of = Arc::new(move |j| hold(&lr).get(j).cloned());
        let drain = || std::mem::take(&mut *hold(&told));
        let seats = |r: &[(String, String, String)]| r.iter().map(|(s, ..)| s.clone()).collect::<Vec<_>>();
        let nm = || st.get().1 + 1;

        watch.round(at(nm())).unwrap();
        let r1 = drain();
        assert_eq!(seats(&r1), ["bob"], "only blamed author bob must be asked: {r1:?}");
        assert!(r1[0].2.contains("lane/drain") && !r1[0].2.contains("lane/u1"), "{}", r1[0].2);

        // Same first red: subsequent run with unreadable prior log shifts intro, yet already-asked bob must NOT be asked again (nor lead paged).
        let (h5, p5) = merge("lane/u4", &[("u.txt", "4\n")]); land("lane/u4", "eve", &h5, &p5);
        lint(&h5, &p5, "failed", "j1b");
        watch.lints.get_mut("toy").unwrap().jobs.clear();
        hold(&logs).remove("j1");
        hold(&logs).insert("j1b".into(), w.into());
        watch.round(at(nm() + 1)).unwrap();
        assert!(drain().is_empty(), "already-asked lane for same first red must not be asked again");

        // Direct + basename hits in one window split by blamed author; innocent third author gets nothing.
        let (hc, pc) = merge("lane/fix", &[("rust/crates/fleetd-front/src/lib.rs", &lib_old)]); land("lane/fix", "bob", &hc, &pc);
        lint(&hc, &pc, "passed", "jc1");
        let (h6, p6) = merge("lane/b-lf", &[("rust/crates/fleetd-gates/src/lanefill.rs", "fn k() {\n    let a = 1;\n    let b = 9;\n}\n")]); land("lane/b-lf", "bob", &h6, &p6);
        let (h7, p7) = merge("lane/c-oo", &[("rust/crates/fleetd-gates/src/old_only.rs", "fn o() {\n    let a = 1;\n    let b = 8;\n}\n")]); land("lane/c-oo", "cid", &h7, &p7);
        let (h8, p8) = merge("lane/d-in", &[("u.txt", "5\n")]); land("lane/d-in", "dan", &h8, &p8);
        lint(&h8, &p8, "failed", "j2a");
        lint(&h8, &p8, "failed", "j2");
        hold(&logs).insert("j2".into(), "FAIL s: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3: u\nFAIL d: 1 finding(s)\n  BAD rust/crates/fleetd-gates/src/old_only.rs:3: x\n".into());
        watch.round(at(nm() + 2)).unwrap();
        let r3 = drain();
        assert_eq!(seats(&r3), ["bob", "cid"], "{r3:?}");
        assert!(r3[0].2.contains("STORE_UNDECLARED") && !r3[0].2.contains("BAD"), "{}", r3[0].2);
        assert!(r3[1].2.contains("BAD") && !r3[1].2.contains("STORE_UNDECLARED"), "{}", r3[1].2);
    }

    #[test]
    fn blame_falls_back_on_unchanged_or_lineless_finding() {
        let home = Home::new("lints-15390-fallback");
        let held = Held::default();
        home.log(1, &beats());
        let (c0, c1, c2) = (oid('a'), oid('b'), oid('c'));
        let pl = |c: &str, p: &str| json!({"commit": c, "tree": oid('d'), "parent": p});
        let land_row = |m: u64, ch: &str, au: &str, c: &str, p: &str| (m, json!({"landed": {"change": ch, "author": au, "place": pl(c, p), "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}}));
        let ok_row = |m: u64, c: &str, p: &str| (m, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": pl(c, p), "answer": "passed", "runner": "r", "job": "jt", "started_ms": T, "ended_ms": T + m * MIN, "core_ms": 1}}));
        let lint_row = |m: u64, c: &str, p: &str, ans: &str, j: &str| (m, json!({"answered": {"check": "lints", "place": pl(c, p), "answer": ans, "runner": "r", "job": j, "started_ms": T, "ended_ms": T + m * MIN, "core_ms": 1}}));
        home.log(5, &[
            land_row(1, "lane/base", "ann", &c0, &oid('1')), ok_row(1, &c0, &oid('1')), lint_row(2, &c0, &oid('1'), "passed", "j0"),
            land_row(3, "lane/eve", "eve", &c1, &c0), ok_row(3, &c1, &c0),
            land_row(4, "lane/fay", "fay", &c2, &c1), ok_row(4, &c2, &c1),
            lint_row(5, &c2, &c1, "failed", "j1a"), lint_row(6, &c2, &c1, "failed", "j1"),
        ]);
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| { if k.starts_with("land-lints/") { hold(&sink).push((s.into(), t.into())); } Ok(()) }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        watch.log_of = Arc::new(|_| Some("FAIL o: 1 finding(s)\n  OLD src/old.rs:2: old\nFAIL n: 1 finding(s)\n  NO_LINE .state/t.json: no line\n".into()));
        // Line 2 predates the clean check (`oid('9')`) and ends with `;`, so neighbor line 3 (changed by `c1`) must NOT spill into line 2.
        let c1_clone = c1.clone();
        watch.blame_of = Arc::new(move |_, _, _, _| Some(vec![(oid('9'), "    let unchanged = 1;".into()), (c1_clone.clone(), "    let neighbor = 7;".into())]));
        watch.round(at(7)).unwrap();
        let rows = hold(&told).clone();
        let seats: Vec<&str> = rows.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(seats, ["eve", "fay"], "unchanged line and no-line must ask all window lanes: {rows:?}");
        assert!(rows.iter().all(|(_, t)| t.contains("OLD") && t.contains("NO_LINE")), "{rows:?}");
    }

    /// danger: reached-people (goal/12): every finding whose path missed the store's `cat-file` used to pay a
    /// whole-tree `ls-tree -r` of the blamed commit — one per path per round. The listing is now read once per commit
    /// and shared by every blame of it, while `cat-file` hits and suffix-resolved paths answer exactly as before.
    #[test]
    fn missed_paths_of_one_commit_share_one_tree_read() {
        let home = Home::new("blame-tree-read");
        let work = home.0.join(fleetd_land::desk::DIR).join("toy");
        std::fs::create_dir_all(work.join("rust/crates/fleetd-gates/src")).unwrap();
        std::fs::write(work.join("rust/crates/fleetd-gates/src/real.rs"), "fn r() {\n    let a = 1;\n}\n").unwrap();
        std::fs::write(work.join("u.txt"), "0\n").unwrap();
        let git = |args: &[&str]| git_in(&work, args);
        git(&["init", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let blame = blame_in_store(&home.0);
        let store = fleetd_land::desk::store_of(&home.0, "toy").join(".git");
        let reads = || ls_tree_reads(&store, &base);
        let before = reads();
        // What a round's findings cost the store: four paths the commit does not hold, one `rust/` hit,
        // one suffix hit. Before the cure the four misses were four whole-tree reads.
        for i in 0..4 {
            assert_eq!(blame("toy", &base, &format!("zzz/miss{i}.rs"), 3), None);
        }
        assert!(blame("toy", &base, "rust/crates/fleetd-gates/src/real.rs", 3).is_some(), "cat-file hit must still blame");
        assert!(blame("toy", &base, "fleetd-gates/src/real.rs", 3).is_some(), "suffix hit must still resolve through the shared listing");
        assert_eq!(blame("toy", &base, "zzz/miss9.rs", 3), None);
        assert_eq!(reads() - before, 1, "every missed path of one commit must share ONE ls-tree read");
    }

    #[test]
    fn stale_whole_round_says_not_tested_and_tells_keeper_once_per_spell() {
        let home = Home::new("not-tested-15398");
        std::fs::create_dir_all(home.0.join("fab/_global")).unwrap();
        std::fs::write(home.0.join("fab/_global/settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "seat-land"}"#).unwrap();

        let held = Held::default();
        let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| {
                if k.starts_with("land-not-tested/") { hold(&sink).push((s.into(), k.into(), t.into())); }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let sha_of = |n: u64| format!("{:012x}{:028x}", 0x1000_0000_0000u64 + n, n);
        let base = "799bf860ad4c60017667223aee4faa90c6015fe5".to_owned();
        let beats_m = |m: u64| ["enter", "behind", "take_out", "scans"].map(|p| (m, json!({"beat": {"part": p, "round": m + 1, "did": "went round"}}))).to_vec();
        let round_m = |m: u64, h: &str| (m, json!({"beat": {"part": "behind", "round": m + 1, "did": format!("head {h}: 17 passed, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red"), "ended": {"asked": 17, "answered": 17}}}));
        let land_m = |m: u64, ch: &str, c: &str, p: &str| (m, json!({"landed": {"change": ch, "author": "ann", "place": {"commit": c, "tree": oid('d'), "parent": p}, "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T + m * MIN, "waited": []}}));
        let mut seq = 1u64;
        let mut add = |rows: &[(u64, Value)]| { home.log(seq, rows); seq += rows.len() as u64; };

        // 1) 0 landings after an old round (5 h) stays green, 0 rows.
        let mut r = beats_m(0);
        r.extend([land_m(1, "lane/base", &base, &sha_of(0)), round_m(2, &base)]);
        r.extend(beats_m(300));
        add(&r);
        watch.round(at(301)).unwrap();
        let l0 = hold(&held).main_lines(&[], at(301)).unwrap().remove(0);
        assert!(l0.starts_with("main of toy is green at 799bf860ad4c") && hold(&told).is_empty(), "{l0}");

        // 2) 3 recent landings stay green; custom setting bar (2 landings) flags it NOT TESTED.
        let (mut prev, mut r) = (base.clone(), Vec::new());
        for i in 1..=3u64 { let c = sha_of(i); r.push(land_m(305 + i, &format!("lane/r{i}"), &c, &prev)); prev = c; }
        r.extend(beats_m(315));
        add(&r);
        watch.round(at(316)).unwrap();
        let lf = hold(&held).main_lines(&[], at(316)).unwrap().remove(0);
        assert!(lf.starts_with(&format!("main of toy is green at {}", &prev[..12])) && hold(&told).is_empty(), "{lf}");
        assert!(lf.contains("3 landings since that round, the oldest 10 min ago"), "{lf}");
        let mut tight = Conf::read(&|_| None);
        tight.not_tested_landings = 2;
        tight.not_tested_after_s = 300.0;
        let lt = hold(&held).main_lines_with(&[], at(316), tight.not_tested_bar(), MainBars::default()).unwrap().remove(0);
        assert!(lt.starts_with("main of toy is NOT TESTED since 799bf860ad4c, 3 landings") && !lt.contains("green"), "{lt}");

        // 3) >20 landings behind for over 30 min (even with another round on old `base`) -> NOT TESTED + ONE keeper row
        // across hours. A count alone never rings.
        let mut r = Vec::new();
        for i in 4..=21u64 { let c = sha_of(i); r.push(land_m(316 + i, &format!("lane/r{i}"), &c, &prev)); prev = c; }
        r.push(round_m(340, &base));
        r.extend(beats_m(340));
        add(&r);
        watch.round(at(341)).unwrap();
        let l12 = hold(&held).main_lines(&[], at(318)).unwrap().remove(0);
        assert!(l12.starts_with("main of toy is green at ") && l12.contains("21 landings since that round, the oldest 12 min ago"), "{l12}");
        assert!(hold(&held).main_lines(&[], at(337)).unwrap()[0].starts_with("main of toy is NOT TESTED since 799bf860ad4c, 21 landings"));
        let l21 = hold(&held).main_lines(&[], at(341)).unwrap().remove(0);
        assert!(l21.starts_with("main of toy is NOT TESTED since 799bf860ad4c, 21 landings") && !l21.contains("green"), "{l21}");
        let j: Value = serde_json::from_str(&hold(&held).main_lines(&["--json".into()], at(341)).unwrap()[0]).unwrap();
        assert_eq!((&j[0]["state"], &j[0]["not_tested_since"], &j[0]["not_tested_landings"]), (&json!("not_tested"), &json!("799bf860ad4c"), &json!(21)), "{j}");
        for h in [1u64, 2, 3] { add(&beats_m(341 + h * 60)); watch.round(at(342 + h * 60)).unwrap(); }
        let r1 = hold(&told).clone();
        assert_eq!(r1.len(), 1, "one row per spell, not one an hour: {r1:?}");
        assert_eq!((r1[0].0.as_str(), r1[0].1.as_str()), ("seat-land", "land-not-tested/toy/799bf860ad4c60017667223aee4faa90c6015fe5"));
        assert!(r1[0].2.starts_with("[ACT] @seat-land toy: main of toy is NOT TESTED since 799bf860ad4c, 21 landings"), "{}", r1[0].2);
        // Cold restart reuses the exact same durable operation key so chat dedups it.
        Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None).round(at(523)).unwrap();
        assert_eq!(hold(&told).last().unwrap().1, r1[0].1);

        // 4) Catch-up returns to green; >2h with 3 landings triggers NOT TESTED and ONE new keeper row.
        let mut r = vec![round_m(530, &prev)];
        r.extend(beats_m(530));
        add(&r);
        watch.round(at(531)).unwrap();
        assert!(hold(&held).main_lines(&[], at(531)).unwrap()[0].starts_with(&format!("main of toy is green at {}", &prev[..12])));
        let mut r = vec![land_m(533, "lane/slow1", &sha_of(97), &prev), land_m(534, "lane/slow2", &sha_of(98), &sha_of(97)), land_m(535, "lane/slow", &sha_of(99), &sha_of(98))];
        r.extend(beats_m(660));
        add(&r);
        watch.round(at(661)).unwrap();
        let la = hold(&held).main_lines(&[], at(661)).unwrap().remove(0);
        assert!(la.starts_with(&format!("main of toy is NOT TESTED since {}, 3 landings", &prev[..12])) && !la.contains("green"), "{la}");
        let r2 = hold(&told).clone();
        assert_eq!(r2.len(), 3, "new spell after catch-up must tell keeper once again: {r2:?}");
        assert_ne!(r2[0].1, r2[2].1);

        let head = sha_of(99);
        let place_of = |c: &str, p: &str| json!({"commit": c, "tree": oid('d'), "parent": p});
        let listed = |m: u64, place: &Value, reads: Value| (m, json!({"listed": {"place": place.clone(), "reads": reads, "guards": [], "gone": []}}));
        let passed = |m: u64, place: &Value, t: &str| (m, json!({"answered": {"check": {"test": ["p", "suite", t]}, "place": place.clone(), "answer": "passed", "runner": "r", "job": "jc", "started_ms": T + m * MIN, "ended_ms": T + m * MIN, "core_ms": 1}}));
        let place = place_of(&head, &prev);
        let both = json!([[["p", "suite", "m::one"], null], [["p", "suite", "m::two"], null]]);
        let mut r = vec![listed(662, &place, both.clone()), passed(663, &place, "m::one"), passed(664, &place, "m::two")];
        r.extend(beats_m(665));
        add(&r);
        watch.round(at(666)).unwrap();
        let lc = hold(&held).main_lines(&[], at(666)).unwrap().remove(0);
        assert!(lc.starts_with(&format!("main of toy is green at {}", &head[..12])) && lc.contains("2 of 2 have answered there") && !lc.contains("NOT TESTED"), "{lc}");

        // A newer head with one of its three listed tests never answered owes that answer: NOT TESTED stands.
        let next = sha_of(100);
        let newer = place_of(&next, &head);
        let three = json!([[["p", "suite", "m::one"], null], [["p", "suite", "m::two"], null], [["p", "suite", "m::three"], null]]);
        let mut r = vec![land_m(667, "lane/third", &next, &head), listed(668, &newer, three), passed(669, &newer, "m::one"), passed(670, &newer, "m::two")];
        r.extend(beats_m(671));
        add(&r);
        watch.round(at(672)).unwrap();
        let lo = hold(&held).main_lines(&[], at(672)).unwrap().remove(0);
        assert!(lo.starts_with(&format!("main of toy is NOT TESTED since {}, 4 landings", &prev[..12])) && lo.contains("2 of 3 have answered there") && !lo.contains("green"), "{lo}");
    }

    #[test]
    fn a_finding_is_the_same_by_its_word_and_file_never_its_numbers() {
        // The two real answers with invented numbers: same words, only the counts differ.
        let grew = |n: usize, over: usize| {
            format!("FAIL reach: 1 finding(s)\n  DEPTH_GREW dead parts: the dead parts grew to {n} lines, the committed total in checks/reach-callers-baseline.json (207 parts, 1776 lines) held {} ({over} over); the tree holds {n} lines, which is what DEAD_PARTS prints and the Work page shows; retire old pieces (delete the dead part, or wire it) so the count only falls [ran at {}]\nexit status 1\n", n - over, format!("{n:x}").repeat(10))
        };
        let first = parse_findings(&grew(1525, 25));
        let second = parse_findings(&grew(1533, 33));
        assert_eq!(first.findings.len(), 1, "{:?}", first.findings);
        assert_eq!(first.findings[0].key, second.findings[0].key, "a count that moved is the same finding: {:?} vs {:?}", first.findings[0].key, second.findings[0].key);
        assert!(first.findings[0].key.contains("DEPTH_GREW dead parts"), "{}", first.findings[0].key);
        // A word that is not a number still tells findings apart.
        let reworded = parse_findings("FAIL reach: 1 finding(s)\n  DEPTH_GREW dead parts: the dead parts grew to 1540 lines on another day\n");
        assert_ne!(reworded.findings[0].key, first.findings[0].key, "a say that says something else is another finding");
        let other = parse_findings("FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3606: unlisted\n");
        assert_ne!(other.findings[0].key, first.findings[0].key);

        let home = Home::new("lints-depth-grew-1226");
        let held = Held::default();
        home.log(1, &beats());
        let (c0, c1, c2, c3, c4) = (oid('a'), oid('b'), oid('c'), oid('d'), oid('e'));
        let pl = |c: &str, p: &str| json!({"commit": c, "tree": oid('d'), "parent": p});
        let land_row = |m: u64, ch: &str, au: &str, c: &str, p: &str| (m, json!({"landed": {"change": ch, "author": au, "place": pl(c, p), "touched": {"paths": ["a.rs"], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}}));
        let ok_row = |m: u64, c: &str, p: &str| (m, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": pl(c, p), "answer": "passed", "runner": "r", "job": "jt", "started_ms": T, "ended_ms": T + m * MIN, "core_ms": 1}}));
        let lint_row = |m: u64, c: &str, p: &str, ans: &str, j: &str| (m, json!({"answered": {"check": "lints", "place": pl(c, p), "answer": ans, "runner": "r", "job": j, "started_ms": T, "ended_ms": T + m * MIN, "core_ms": 1}}));
        let mut seq = 5u64;
        let mut add = |rows: &[(u64, Value)]| {
            home.log(seq, rows);
            seq += rows.len() as u64;
        };
        add(&[
            land_row(1, "lane/base", "ann", &c0, &oid('1')), ok_row(1, &c0, &oid('1')), lint_row(2, &c0, &oid('1'), "passed", "j0"),
            land_row(3, "lane/first", "ann", &c1, &c0), ok_row(3, &c1, &c0), lint_row(4, &c1, &c0, "failed", "j1"),
            land_row(5, "lane/mid", "bob", &c2, &c1), ok_row(5, &c2, &c1), lint_row(6, &c2, &c1, "failed", "j2"),
        ]);
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| { if k.starts_with("land-lints/") { hold(&sink).push((s.into(), t.into())); } Ok(()) }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let logs: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let lr = Arc::clone(&logs);
        watch.log_of = Arc::new(move |j| hold(&lr).get(j).cloned());
        let drain = || std::mem::take(&mut *hold(&told));
        hold(&logs).insert("j1".into(), grew(1525, 25));
        hold(&logs).insert("j2".into(), grew(1533, 33));

        // The red is told once, naming the lane that landed before the first check holding it.
        watch.round(at(7)).unwrap();
        let r1 = drain();
        assert_eq!(r1.len(), 1, "{r1:?}");
        assert_eq!(r1[0].0, "ann", "{}", r1[0].1);
        assert!(r1[0].1.contains("DEPTH_GREW dead parts") && r1[0].1.contains("landed since it passed: lane/first of ann") && !r1[0].1.contains("lane/mid"), "{}", r1[0].1);

        add(&[
            land_row(8, "lane/mid2", "cid", &c3, &c2), ok_row(8, &c3, &c2), lint_row(9, &c3, &c2, "failed", "j3"),
        ]);
        hold(&logs).insert("j3".into(), grew(1540, 40));
        watch.round(at(10)).unwrap();
        assert!(drain().is_empty(), "the same finding by its word and file, whatever its numbers, is already told");

        add(&[
            land_row(11, "lane/late", "dan", &c4, &c3), ok_row(11, &c4, &c3), lint_row(12, &c4, &c3, "failed", "j4"),
        ]);
        hold(&logs).insert("j4".into(), "FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED lanefill.rs:3606: unlisted\n".into());
        watch.round(at(13)).unwrap();
        let r2 = drain();
        assert_eq!(r2.len(), 1, "{r2:?}");
        assert_eq!(r2[0].0, "dan");
        assert!(r2[0].1.contains("STORE_UNDECLARED lanefill.rs:3606"), "{}", r2[0].1);
        assert!(r2[0].1.contains("(last check without this finding): lane/late of dan"), "{}", r2[0].1);
        assert!(!r2[0].1.contains("lane/mid2") && !r2[0].1.contains("lane/mid") && !r2[0].1.contains("lane/first"), "{}", r2[0].1);
    }

    #[test]
    fn a_finding_that_names_its_file_rings_the_landing_that_last_landed_it() {
        let home = Home::new("lints-17156-path");
        let held = Held::default();
        home.log(1, &beats());
        let (c0, c1, c2, c3, again) = (oid('a'), oid('b'), oid('c'), oid('d'), oid('2'));
        let pl = |c: &str, p: &str| json!({"commit": c, "tree": oid('d'), "parent": p});
        let land_row = |m: u64, ch: &str, au: &str, c: &str, p: &str, path: &str| (m, json!({"landed": {"change": ch, "author": au, "place": pl(c, p), "touched": {"paths": [path], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": []}}));
        let ok_row = |m: u64, c: &str, p: &str| (m, json!({"answered": {"check": {"test": ["p", "suite", "m::it_holds"]}, "place": pl(c, p), "answer": "passed", "runner": "r", "job": "jt", "started_ms": T, "ended_ms": T + m * MIN, "core_ms": 1}}));
        let lint_row = |m: u64, c: &str, p: &str, ans: &str, j: &str| (m, json!({"answered": {"check": "lints", "place": pl(c, p), "answer": ans, "runner": "r", "job": j, "started_ms": T, "ended_ms": T + m * MIN, "core_ms": 1}}));
        home.log(5, &[
            land_row(1, "lane/base", "ann", &c0, &oid('1'), "a.rs"), ok_row(1, &c0, &oid('1')), lint_row(2, &c0, &oid('1'), "passed", "j0"),
            land_row(3, "lane/one", "bob", &c1, &c0, "rust/crates/x/src/other.rs"),
            land_row(4, "lane/two", "cid", &c2, &c1, "docs/x.md"),
            land_row(5, "lane/three", "dan", &c3, &c2, "docs/notlanefill.rs"), ok_row(5, &c3, &c2), lint_row(6, &c3, &c2, "failed", "j1"),
            // Red twice: the watch tells nobody of a check that failed once.
            land_row(6, "lane/after", "gus", &again, &c3, "z.rs"), ok_row(6, &again, &c3), lint_row(7, &again, &c3, "failed", "j1b"),
        ]);
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| { if k.starts_with("land-lints/") { hold(&sink).push((s.into(), t.into())); } Ok(()) }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        let named = "FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED docs/x.md:3606: unlisted\n";
        let nobodys = "FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED elsewhere.rs:7: unlisted\n";
        watch.log_of = Arc::new(move |j| match j { "j1" | "j1b" => Some(named.to_owned()), "j2" => Some(format!("{named}  STORE_UNDECLARED elsewhere.rs:7: unlisted\n")), _ => None });
        let drain = || { let mut v = std::mem::take(&mut *hold(&told)); v.sort(); v };
        let seats = |r: &[(String, String)]| r.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>();
        watch.round(at(8)).unwrap();
        let first = drain();
        assert_eq!(seats(&first), ["cid"], "only the lane that touched docs/x.md must be asked: {first:?}");
        assert!(first[0].1.contains("lane/two of cid") && first[0].1.contains("STORE_UNDECLARED docs/x.md:3606"), "{}", first[0].1);
        assert!(first[0].1.contains("lanes that touched docs/x.md"), "{}", first[0].1);
        assert!(!first[0].1.contains("line brought by"), "{}", first[0].1);

        // Nobody in the window touched the file that is named: all are asked, as before.
        assert_eq!(parse_findings(nobodys).findings.len(), 1);
        let (c4, c5) = (oid('4'), oid('5'));
        home.log(16, &[
            land_row(9, "lane/four", "eve", &c4, &again, "b.rs"), land_row(9, "lane/five", "fay", &c5, &c4, "c.rs"),
            ok_row(9, &c5, &c4), lint_row(10, &c5, &c4, "failed", "j2"),
        ]);
        watch.round(at(11)).unwrap();
        let second = drain();
        assert_eq!(seats(&second), ["eve", "fay"], "{second:?}");

        // A finding whose message names a second path before its own FILE:LINE is laid to the FILE:LINE's file, never to the
        // second path: the lane that touched Cargo.toml is not rung for a red that stands at docs/x.md:3606.
        let home3 = Home::new("lints-17156-secondpath");
        let held3 = Held::default();
        home3.log(1, &beats());
        let (d0, d1, d2) = (oid('a'), oid('b'), oid('c'));
        home3.log(5, &[
            land_row(1, "lane/base", "ann", &d0, &oid('1'), "a.rs"), ok_row(1, &d0, &oid('1')), lint_row(2, &d0, &oid('1'), "passed", "j0"),
            land_row(3, "lane/one", "bob", &d1, &d0, "Cargo.toml"),
            land_row(4, "lane/two", "cid", &d2, &d1, "docs/x.md"), ok_row(4, &d2, &d1), lint_row(5, &d2, &d1, "failed", "k1"),
            land_row(6, "lane/three", "dan", &oid('3'), &d2, "z.rs"), ok_row(6, &oid('3'), &d2), lint_row(7, &oid('3'), &d2, "failed", "k1b"),
        ]);
        let told3: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink3 = Arc::clone(&told3);
        let binds3 = Binds {
            tell: Arc::new(move |s: &str, t: &str, k: &str| { if k.starts_with("land-lints/") { hold(&sink3).push((s.into(), t.into())); } Ok(()) }),
            ..binds_of(&home3.0)
        };
        let mut watch3 = Watch::new(&held3, &binds3, &Conf::read(&|_| None), None);
        let second_path = "FAIL store-placement: 1 finding(s)\n  STORE_UNDECLARED Cargo.toml docs/x.md:3606: unlisted\n";
        watch3.log_of = Arc::new(move |j| match j { "k1" | "k1b" => Some(second_path.to_owned()), _ => None });
        watch3.round(at(8)).unwrap();
        let third = hold(&told3).clone();
        assert_eq!(seats(&third), ["cid"], "the lane that touched Cargo.toml must not be rung for a red at docs/x.md: {third:?}");
        assert!(third[0].1.contains("lanes that touched docs/x.md"), "{}", third[0].1);
    }
    /// danger: reached-people: `fleet q main TEST --json` answered [] before it ever searched by name, so a reader took no red for none.
    #[test]
    fn a_test_name_answers_the_same_in_json_as_in_the_plain_form() {
        let home = Home::new("qmain-json");
        let held = Held::default();
        home.log(1, &[landed("lane/a", 'a', 'e', 0), answered('a', 'e', "failed", 1)]);
        hold(&held).look(&home.0, at(4));
        let plain = hold(&held).main_lines(&["m::it_holds".to_owned()], at(4)).unwrap();
        assert!(plain[0].contains("RED p suite m::it_holds"), "{plain:?}");
        let by_json = hold(&held).main_lines(&["m::it_holds".to_owned(), "--json".to_owned()], at(4)).unwrap();
        let said: Value = serde_json::from_str(&by_json[0]).unwrap();
        assert_eq!(said, Value::Array(plain.clone().into_iter().map(Value::String).collect()), "{by_json:?} against {plain:?}");
    }

    /// danger: reached-people: a take-out inside the window of a change that landed before it was never counted, so a reader saw a clean window.
    #[test]
    fn a_take_out_inside_the_window_is_counted_whether_the_landing_was() {
        let home = Home::new("lands-out");
        let held = Held::default();
        let undo = format!("{:040x}", 3000);
        home.log(1, &[landed("lane/old", 'a', 'e', 0),
            (30, json!({"taken_out": {"change": "lane/old", "commit": undo, "because": {"test": json!(["p", "suite", "m::it_holds"])} }}))]);
        hold(&held).look(&home.0, at(31));
        let doc: Value = serde_json::from_str(&hold(&held).lands(&["--hours".to_owned(), "0.25".to_owned(), "--json".to_owned()], at(31)).unwrap()[0]).unwrap();
        assert_eq!((&doc["landed"], &doc["taken_out"]), (&json!(0), &json!(1)), "{doc}");
        assert_eq!(doc["rows"].as_array().map_or(0, Vec::len), 1, "{doc}");
        assert_eq!(doc["rows"][0]["change"], json!("lane/old"), "{doc}");
        let plain = hold(&held).lands(&["--hours".to_owned(), "0.25".to_owned()], at(31)).unwrap();
        assert_eq!(plain[0], "0 landed in 0.25 h (0 pushed past the landing system), 1 taken out in that time; 0 with a test's answer", "{plain:?}");
    }

    /// danger: reached-people: `fleet q lands --project a` warned that an unrelated project `b` stands still,
    /// because the blind-project filter omitted `only`.
    #[test]
    fn lands_project_filter_omits_other_projects_still_warning() {
        let home = Home::new("lands-only-blind");
        let dir = home.0.join(fleetd_land::desk::DIR);
        let template: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("toy.json")).unwrap()).unwrap();
        std::fs::remove_file(dir.join("toy.json")).unwrap();
        for name in ["a", "b"] {
            let mut doc = template.clone();
            doc["project"]["name"] = json!(name);
            doc["log"] = json!(dir.join(format!("{name}.jsonl")));
            std::fs::write(dir.join(format!("{name}.json")), doc.to_string()).unwrap();
        }
        let write_log = |name: &str, rows: &[(u64, Value)]| {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{name}.jsonl"))).unwrap();
            for (seq, (at_min, event)) in (1u64..).zip(rows) {
                writeln!(file, "{}", json!({"seq": seq, "at_ms": T + at_min * MIN, "event": event})).unwrap();
            }
        };
        let mut a_rows = beats();
        a_rows.push(landed("lane/a", 'a', 'e', 1));
        write_log("a", &a_rows);
        write_log("b", &[landed("lane/b", 'b', 'e', 1)]);
        let held = Held::default();
        hold(&held).look(&home.0, at(4));

        let by_flag = hold(&held).lands(&["--project".to_owned(), "a".to_owned()], at(4)).unwrap();
        assert!(by_flag.iter().all(|l| !l.contains("stands still") && !l.contains("of b")), "{by_flag:?}");
        let by_pos = hold(&held).lands(&["a".to_owned()], at(4)).unwrap();
        assert!(by_pos.iter().all(|l| !l.contains("stands still") && !l.contains("of b")), "{by_pos:?}");
        let all = hold(&held).lands(&[], at(4)).unwrap();
        assert!(all.iter().any(|l| l.contains("of b: it stands still")), "{all:?}");
        let only_b = hold(&held).lands(&["--project".to_owned(), "b".to_owned()], at(4)).unwrap();
        assert!(only_b.iter().any(|l| l.contains("of b: it stands still")), "{only_b:?}");
    }

    #[test]
    fn a_reader_hold_shows_apart_in_q_lands() {
        let home = Home::new("lands-reader-16171");
        let held = Held::default();
        let row = |min: u64, c: char, reader_ms: u64| (min, json!({"landed": {"change": format!("lane/{c}"), "author": "ann",
            "place": {"commit": oid(c), "tree": oid('d'), "parent": oid('e')},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": T, "waited": [],
            "reader_ms": reader_ms}}));
        let ask = |c: char| (0, json!({"asked": {"id": format!("lane/{c}"), "project": "toy", "author": "ann", "author_family": "x",
            "tip": oid(c), "base": oid('e'), "asked_at_ms": T}}));
        home.log(1, &[ask('a'), ask('b'), row(10, 'a', 90_000), row(20, 'b', 0)]);
        hold(&held).look(&home.0, at(21));
        let doc: Value = serde_json::from_str(&hold(&held).lands(&["--json".to_owned()], at(21)).unwrap()[0]).unwrap();
        let rows = doc["rows"].as_array().unwrap();
        assert_eq!((&rows[0]["took_min"], &rows[0]["reader_min"]), (&json!(8.5), &json!(1.5)), "{doc}");
        assert_eq!((&rows[1]["took_min"], &rows[1]["reader_min"]), (&json!(20.0), &Value::Null), "{doc}");
        let plain = hold(&held).lands(&[], at(21)).unwrap();
        let line = plain.iter().find(|l| l.contains("lane/a")).unwrap();
        assert!(line.contains("reader wait 1.5 min"), "{line}");
    }

    #[test]
    fn three_rounds_in_a_row_with_an_incomplete_parts_listing_are_told_once() {
        let home = Home::new("parts-incomplete-16028");
        std::fs::create_dir_all(home.0.join("fab/_global")).unwrap();
        std::fs::write(home.0.join("fab/_global/settings.json"), r#"{"tasks.trunk_keeper.escalation_seat": "seat-land"}"#).unwrap();
        let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            // `hold` is this tree's own locker and `tell` runs under a look that already holds it; a plain lock
            // keeps the two apart.
            tell: Arc::new(move |s: &str, t: &str, k: &str| {
                if k.starts_with("land-parts-incomplete/") { sink.lock().unwrap().push((s.into(), t.into(), k.into())); }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let said = || told.lock().unwrap().clone();
        let mut watch = Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None);
        // The words of a sibling project's last beat of the spell: the commit it ran on, its job, and why it ended.
        let bad = format!("parts listing incomplete on {} (job job_a11c ended before its whole listing); falling back to list then ask", oid('b'));
        let beat = |m: u64, r: u64| (m, json!({"beat": {"part": "behind", "round": r, "did": bad.clone()}}));
        let listed = |m: u64| (m, json!({"listed": {"place": {"commit": oid('c'), "tree": oid('d'), "parent": oid('e')}, "reads": [[["src/a.rs", "pkg", "m::it_holds"], null]]}}));
        let whole = |m: u64| (m, json!({"beat": {"part": "behind", "round": m + 1, "did": format!("head {}: 9 passed, 0 carried, 0 failed, 0 not answered in 10 core s; 0 due, 0 late, 0 red", oid('b')), "ended": {"asked": 9, "answered": 9}}}));
        let mut seq = 1u64;
        let mut add = |rows: &[(u64, Value)]| { home.log(seq, rows); seq += rows.len() as u64; };

        // One or two such rounds say nothing: the seat that lands hears nothing yet.
        add(&[beat(1, 1), beat(2, 2)]);
        watch.round(at(3)).unwrap();
        assert!(said().is_empty(), "two rounds of an incomplete listing are no spell yet: {:?}", said());

        // Three in a row: ONE line, to the seat that lands, naming the project, the last why with its job and since when.
        add(&[beat(3, 3)]);
        watch.round(at(4)).unwrap();
        let one = said();
        assert_eq!(one.len(), 1, "three rounds in a row are one line: {one:?}");
        let (seat, text, key) = &one[0];
        assert_eq!(seat, "seat-land", "{seat}");
        assert!(!text.contains('\n'), "one line, never many: {text}");
        assert!(text.contains("toy") && text.contains("3 rounds in a row"), "{text}");
        assert!(text.contains("job job_a11c") && text.contains("ended before its whole listing"), "{text}");
        assert!(text.contains(&pt(T + MIN, at(4))), "since when: {text}");
        assert!(key.ends_with(&format!("/{}", T + MIN)), "one spell is one line, keyed by its first beat: {key}");

        // A look more of the same spell says nothing again: the spell was told, not the beat.
        watch.round(at(5)).unwrap();
        assert_eq!(said().len(), 1, "one spell is one line: {:?}", said());

        // A round whose parts came whole ends the spell, and the spell that follows is told on its own.
        add(&[whole(6), beat(7, 7), beat(8, 8), beat(9, 9)]);
        watch.round(at(10)).unwrap();
        let twice = said();
        assert_eq!(twice.len(), 2, "a round whose parts came whole ends the spell: {twice:?}");
        assert_ne!(twice[1].2, one[0].2, "each spell keys a line of its own: {:?}", twice[1].2);

        // So does a newer commit that listed: the spell that follows is told too.
        add(&[listed(11), beat(12, 12), beat(13, 13), beat(14, 14)]);
        watch.round(at(15)).unwrap();
        assert_eq!(said().len(), 3, "a newer commit that listed ends the spell too: {:?}", said());
    }

    #[test]
    fn q_main_keeps_last_reading_with_age_over_restart_until_first_live_look() {
        let home = Home::new("kept-main-17483");
        let mut rows = beats_at(9);
        rows.extend([landed("lane/a", 'a', 'e', 8), answered('a', 'e', "failed", 9)]);
        home.log(1, &rows);

        let binds = binds_of(&home.0);
        let conf = Conf::read(&|_| None);
        let held1 = Held::default();
        let mut watch1 = Watch::new(&held1, &binds, &conf, None);
        watch1.round(at(10)).unwrap();

        let snap = home.0.join("_global/.state/land-main-last.json");
        assert!(snap.is_file(), "watch round must persist the last main reading atomically at {}", snap.display());

        // (a) Restart 4 minutes later: before the first live look, `fleet q main` serves the kept red reading + age.
        let held2 = Held::default();
        let mut watch2 = Watch::new(&held2, &binds, &conf, None);
        let plain = hold(&held2).main_lines(&[], at(14)).expect("kept reading 4 min old must answer");
        assert!(plain[0].starts_with("main of toy is RED"), "{}", plain[0]);
        assert!(plain[0].contains("read 4 min ago, before the last start"), "age must be on the lead line: {}", plain[0]);
        assert!(plain.iter().any(|l| l.contains("RED p suite m::it_holds")), "must hold its reds: {plain:?}");

        // Test-name query on kept snapshot also carries the age.
        let by_test = hold(&held2).main_lines(&["m::it_holds".to_owned()], at(14)).expect("test query on kept red");
        assert!(by_test[0].contains("RED p suite m::it_holds") && by_test[0].contains("read 4 min ago, before the last start"), "{by_test:?}");

        // JSON carries stale markers and aged line.
        let json_out = hold(&held2).main_lines(&["--json".to_owned()], at(14)).expect("kept json");
        let parsed: Vec<Value> = serde_json::from_str(&json_out[0]).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["state"], json!("red"));
        assert_eq!(parsed[0]["stale"], json!(true));
        assert_eq!(parsed[0]["read_age_min"], json!(4));
        assert!(parsed[0]["line"].as_str().unwrap().contains("read 4 min ago, before the last start"));

        // Invariant 3: incidents / gates / lands / waits MUST NOT read the kept disk snapshot before first live look.
        assert_eq!(hold(&held2).still(at(14)).0, None, "land-still incident must stay UNKNOWN before first look");
        assert_eq!(hold(&held2).main_red(at(14), 1.0).0, None, "main-red incident must stay UNKNOWN before first look");
        assert!(hold(&held2).lands(&[], at(14)).is_err(), "q lands must stay UNKNOWN before first look");
        assert!(hold(&held2).waits(at(14)).is_err(), "q waits must stay UNKNOWN before first look");
        assert!(hold(&held2).flaked().is_empty(), "flaked must stay empty before first look");

        // (b) Too-old kept reading (> 30 min) -> UNKNOWN as today.
        let too_old = hold(&held2).main_lines(&[], at(45)).unwrap_err();
        assert!(too_old.contains("main UNKNOWN") && too_old.contains("has not looked yet"), "{too_old}");

        // (c) After first live look completes -> live reading replaces the kept snapshot (no age suffix).
        let mut cured = beats_at(15);
        cured.push(answered('a', 'e', "passed", 15));
        home.log(1 + rows.len() as u64, &cured);
        watch2.round(at(16)).unwrap();
        let live = hold(&held2).main_lines(&[], at(16)).unwrap();
        assert!(live[0].starts_with("main of toy is green at"), "{}", live[0]);
        assert!(!live[0].contains("before the last start"), "live reading must replace kept snapshot: {}", live[0]);

        // (d) Kept GREEN reading after another restart: MUST say age on the same line and NEVER read as "green now" or JSON "green".
        let held3 = Held::default();
        let _watch3 = Watch::new(&held3, &binds, &conf, None);
        let kept_green = hold(&held3).main_lines(&[], at(20)).expect("kept green 4 min old must answer");
        assert!(kept_green[0].starts_with("main of toy was green at"), "must use past tense: {}", kept_green[0]);
        assert!(kept_green[0].contains("read 4 min ago, before the last start"), "{}", kept_green[0]);
        assert!(!kept_green[0].contains("is green") && !kept_green[0].contains("green now"), "{}", kept_green[0]);
        let kept_green_json: Vec<Value> = serde_json::from_str(&hold(&held3).main_lines(&["--json".to_owned()], at(20)).unwrap()[0]).unwrap();
        assert_eq!(kept_green_json[0]["state"], json!("stale_green"), "JSON state must never be live green: {}", kept_green_json[0]);
        assert_eq!(kept_green_json[0]["stale"], json!(true));
        assert_eq!(kept_green_json[0]["read_age_min"], json!(4));

        // (e) Corrupt / unreadable / missing snapshot files -> UNKNOWN as today.
        std::fs::write(&snap, b"{not valid json").unwrap();
        let held_corrupt = Held::default();
        let _w_corrupt = Watch::new(&held_corrupt, &binds, &conf, None);
        let err = hold(&held_corrupt).main_lines(&[], at(20)).unwrap_err();
        assert!(err.contains("main UNKNOWN") && err.contains("has not looked yet"), "{err}");

        // Future timestamp -> UNKNOWN.
        std::fs::write(&snap, json!({"version": 1, "looked_at": at(25), "projects": {"toy": {"rank": 2, "state": "green", "head": "aaaa", "first": "main of toy is green", "more": [], "fact": {}}}}).to_string()).unwrap();
        let held_future = Held::default();
        let _w_future = Watch::new(&held_future, &binds, &conf, None);
        let err = hold(&held_future).main_lines(&[], at(20)).unwrap_err();
        assert!(err.contains("main UNKNOWN") && err.contains("has not looked yet"), "{err}");

        // Missing file -> UNKNOWN.
        std::fs::remove_file(&snap).unwrap();
        let held_missing = Held::default();
        let _w_missing = Watch::new(&held_missing, &binds, &conf, None);
        let err = hold(&held_missing).main_lines(&[], at(20)).unwrap_err();
        assert!(err.contains("main UNKNOWN") && err.contains("has not looked yet"), "{err}");
    }
}
