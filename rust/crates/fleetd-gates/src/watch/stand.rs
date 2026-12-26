//! The watch over every landing system that stands on this machine: what stands still in it, and what is red on its main.
//!
//! It reads their logs and nothing else, on a clock of its own: a job hung on another one dies with that one. A look reads
//! each log once, only what was written since the last look. Three readers ask what it holds: the incidents `land-still` and
//! `main-red` (fleetd-housekeeping), `fleet q main` with `fleet q lands` (gate 5 of the console's board reads those), and
//! `fleet q waits`. A part that stands still is also told to the seat of the landing by the look that finds it.

use super::{Binds, Conf};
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
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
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
/// What the way out owes is read from the whole log, and this often.
const OWES_MS: u64 = 600_000;
/// A landing-speed metric over this multiple of its own 7-day baseline for `SLOW_LOOKS` consecutive looks is told once.
const SLOW_FACTOR: f64 = 1.5;
const SLOW_LOOKS: u32 = 2;

pub type Held = Arc<Mutex<Stands>>;

/// What the watch holds of every project whose settings lie beside a log.
#[derive(Debug, Default)]
pub struct Stands {
    looked: Option<f64>,
    projects: BTreeMap<String, Follow>,
    /// Settled `*.json` files in `_global/land` proven not to carry a `"project"` field, skipped without re-reading.
    non_project_json: HashMap<PathBuf, FileStamp>,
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
    /// Settled `PROJECT.json` stamp -> `(log_path, trunk)` so unchanged ticks skip re-reading `PROJECT.json`.
    settings_cache: Option<(FileStamp, PathBuf, String)>,
    /// Settled `(PROJECT.json stamp, land.next.projects words)` -> cached `starts` refusal reason.
    starts_cache: Option<StartsCache>,
}

impl Follow {
    fn sync_log(&mut self, log: &Path, trunk: String, now_ms: u64, left_after_ms: Option<u64>) {
        let owes_due = self.owes.0 == 0 || now_ms.saturating_sub(self.owes.0) >= OWES_MS;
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
        let minutes = |mut spans: Vec<(u64, u64)>| {
            spans.sort_unstable();
            let (mut sum, mut at) = (0, begin);
            for (from, to) in spans {
                sum += to.min(end).saturating_sub(from.max(at));
                at = at.max(to);
            }
            sum / 60_000
        };
        let mut red = self.watch.reds.mended.clone();
        red.extend(self.watch.reds.open.iter().map(|r| (r.since_ms, end)));
        let mut both = [red.clone(), self.watch.quiet.clone()].concat();
        if now - s(self.watch.to) > QUIET_S {
            both.push((self.watch.to, end));
        }
        let red = minutes(red);
        [red, minutes(both) - red, end.saturating_sub(begin) / 60_000]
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

    /// The rest of the green line: how many of the head's listed tests have an answer that holds
    /// there, and how the last whole round of tests behind ended. "Green" is no test red; this says
    /// how much of the head is actually answered, so a head with half its answers never reads whole.
    fn green_said(&self, now: f64) -> String {
        let answered = match &self.watch.head_stand {
            Some(stand) => format!(", {} of {} have answered there", stand.tests - stand.red.len() - stand.open.len(), stand.tests),
            None => ", its tests are not listed yet".to_owned(),
        };
        let round = match &self.watch.round {
            Some((at, t, ended)) => {
                let outcome = if t.red > 0 {
                    format!("{} red", t.red)
                } else if t.due == 0 && t.late == 0 && t.unanswered == 0 && t.skipped == 0 {
                    "green".to_owned()
                } else {
                    format!("{} of {} answered, {} due", ended.answered, ended.asked, t.due)
                };
                format!("; whole round last ended at {} ({}): {outcome}", t.head.as_str().get(..12).unwrap_or_default(), pt(*at, now))
            }
            None => "; no whole round has ended yet".to_owned(),
        };
        format!("{answered}{round}")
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
                    follow.sync_log(&kept.log, kept.project.trunk, now_ms, left_after_ms);
                }
                Err(Fault(why)) => {
                    follow.settings_cache = None;
                    follow.why = Some(format!("RED: {why}"));
                }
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
        // One that has landed here before; the settings also name projects that never do in this home.
        for name in crate::land::stand::names_from(projects_words.as_deref().unwrap_or(&[])) {
            let path = fleet_home.join(fleetd_land::desk::DIR).join(format!("{name}.json"));
            if matches!(path.try_exists(), Ok(false)) && fleetd_land::desk::log_of(fleet_home, &name).exists() {
                let follow = Follow { why: Some(format!("RED: no engine can start here: {} is not there", path.display())), ..before.remove(&name).unwrap_or_default() };
                self.projects.insert(name, follow);
            }
        }
        self.looked = Some(now);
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
    fn main_lines(&self, args: &[String], now: f64) -> Result<Vec<String>, String> {
        if let Some(why) = self.asleep(now) {
            return Err(format!("main UNKNOWN: {why}"));
        }
        let json = args.iter().any(|a| a == "--json");
        let args: Vec<&String> = args.iter().filter(|a| *a != "--json").collect();
        let mut said = Vec::new();
        for (name, f) in self.projects.iter().filter(|(name, _)| args.is_empty() || args.contains(name)) {
            // The head is the newest commit that landed, an undo's too: `lands` keeps no landing of
            // its own for one, and the answers said of it are of that commit.
            let head = f.watch.head_commit.as_ref().map_or_else(
                || f.watch.landed.last().map_or("a main where nothing has landed yet", |l| l.commit.as_str().get(..12).unwrap_or_default()),
                |c| c.as_str().get(..12).unwrap_or_default(),
            );
            let (still, mut reds) = (f.still(now), f.watch.reds.open.clone());
            reds.sort_by_key(|r| r.since_ms);
            let check = f.watch.red_lint.as_ref().map(|r| {
                let at = r.first.as_str().get(..12).unwrap_or_default();
                let now = r.newest_commit.as_str().get(..12).unwrap_or_default();
                (r.since_ms, format!("the check behind main of {name} is RED since {at}; newest answer: job {} at {now}", r.newest_job))
            });
            let since = |at_ms: u64| format!("main RED since {} ({:.0} min)", clock_day_hm(Some(s(at_ms))), (now - s(at_ms)) / 60.0);
            let since_ms = reds.first().map(|r| r.since_ms).or_else(|| check.as_ref().map(|(at_ms, _)| *at_ms));
            let state = if since_ms.is_some() { "red" } else if still.is_empty() { "green" } else { "unknown" };
            let mut fact = serde_json::json!({"project": name, "state": state, "since": since_ms.map(s), "tests": reds.len(), "check": check.is_some(),
                "detail": reds.iter().map(|r| r.test.to_string()).collect::<Vec<_>>()});
            let first = match reds.first() {
                Some(red) => (0, format!("{}: {} test(s) of {name}, main at {head}", since(red.since_ms), reds.len())),
                None if check.is_some() => check.as_ref().map(|(at_ms, said)| (0, format!("{}: no test of {name} is red, but {said}; main at {head}", since(*at_ms)))).unwrap_or_default(),
                None if still.is_empty() => (2, format!("main green at {head}: no test of {name} is red{}", f.green_said(now))),
                None => (1, format!("main UNKNOWN at {head}: the landing system of {name} stands still, so nothing tests it")),
            };
            let [red, unknown, covered] = f.day(now);
            let recent = f.watch.reds.mended.iter().filter(|(_, to)| s(*to) >= now - DAY_S).count() + reds.len();
            let day = format!("over 24h: red {red} min in {recent} episode(s), unknown {unknown} min, covered {covered} of 1440 min");
            // Beside red tests it has a line of its own.
            let check = check.filter(|_| !reds.is_empty()).map(|(_, said)| said);
            let more = still.into_iter().chain(reds.iter().map(|r| red_line(r, now))).chain(check).map(|l| format!("  {l}"));
            (fact["line"], fact["red_min"], fact["covered_min"]) = (first.1.clone().into(), red.into(), covered.into());
            said.push((first, std::iter::once(day).chain(more).collect::<Vec<_>>(), fact));
        }
        // A word that is no project is looked for in the names of the open reds of the projects left (contains);
        // each found one is its red line. None found: "no open red matches WORD, main at HEAD", which is true for a
        // typo as well, so it must not say "not red": the watch holds no list of test names.
        if said.is_empty() {
            // No landing system, or none of that name: an empty array, never a red test's line.
            if json {
                return Ok(vec!["[]".into()]);
            }
            if args.is_empty() {
                return Err("main UNKNOWN: no landing system stands here for that".into());
            }
            let words = args.iter().map(|a| a.as_str()).collect::<Vec<_>>();
            let mut hits = Vec::new();
            for (name, f) in &self.projects {
                for r in f.watch.reds.open.iter() {
                    let test = r.test.to_string();
                    if words.iter().any(|w| test.contains(*w) || r.test.name().contains(*w)) {
                        hits.push(format!("{name}: {}", red_line(r, now)));
                    }
                }
            }
            if hits.is_empty() {
                let head_of = |f: &Follow| f.watch.head_commit.as_ref().map_or_else(
                    || f.watch.landed.last().map_or("a main where nothing has landed yet", |l| l.commit.as_str().get(..12).unwrap_or_default()),
                    |c| c.as_str().get(..12).unwrap_or_default(),
                ).to_owned();
                let where_at = match self.projects.len() {
                    0 => "a main where nothing has landed yet".to_owned(),
                    1 => format!("main at {}", head_of(self.projects.values().next().unwrap())),
                    _ => self.projects.iter().map(|(name, f)| format!("{name} at {}", head_of(f))).collect::<Vec<_>>().join(", "),
                };
                return Err(format!("no open red matches {}, {where_at}", words.join(" ")));
            }
            return Ok(hits);
        }
        said.sort_by_key(|((rank, _), ..)| *rank);
        if json {
            return Ok(vec![Value::Array(said.into_iter().map(|(.., fact)| fact).collect()).to_string()]);
        }
        Ok(said.into_iter().flat_map(|((_, first), more, _)| std::iter::once(first).chain(more)).collect())
    }

    /// `fleet q lands [--hours H] [--json]`.
    fn lands(&self, args: &[String], now: f64) -> Result<Vec<String>, String> {
        let hours = match args.iter().position(|a| a == "--hours").map(|i| args.get(i + 1).and_then(|h| h.parse::<f64>().ok())) {
            None => 24.0,
            Some(Some(h)) if h > 0.0 && h.is_finite() => h,
            Some(_) => return Err("--hours takes a number above 0".into()),
        };
        let asleep = self.asleep(now);
        let from = now - hours * DAY_S / 24.0;
        let (mut took, mut mended) = (Vec::new(), Vec::new());
        let (mut open, mut judged, mut landed, mut pushed, mut out) = (0, 0, 0, 0, 0);
        let mut rows = Vec::new();
        for (name, f) in &self.projects {
            for l in f.watch.landed.iter().filter(|l| s(l.at_ms) >= from) {
                landed += 1;
                judged += usize::from(f.watch.reds.judged.contains(&l.commit));
                out += usize::from(l.out.is_some());
                let min = l.asked.as_ref().map(|(_, at)| (s(l.at_ms) - s(*at)).max(0.0) / 60.0);
                pushed += usize::from(min.is_none());
                took.extend(min);
                rows.push((l.at_ms, json!({"project": name, "at": s(l.at_ms), "commit": l.commit, "change": l.change, "author": l.author, "took_min": min, "out": l.out})));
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
            format!("{landed} landed in {hours} h ({pushed} pushed past the landing system), {out} of them taken out again; {judged} with a test's answer"),
            format!("from ask to main: {}", say(&took)),
            format!("from a red test to its cure: {}; {open} red now", say(&mended)),
        ];
        let blind = self.projects.iter().filter(|(_, f)| !f.still(now).is_empty());
        lines.extend(blind.map(|(name, _)| format!("UNKNOWN whether anybody pushed past the landing system of {name}: it stands still, see fleet q main {name}")));
        lines.extend(rows.iter().rev().take(20).map(|(_, r)| {
            let word = |k: &str| r[k].as_str().unwrap_or_default().to_owned();
            // The project's name in front of the line: one list carries all projects, and a reader who cannot
            // tell whose change it is looking at attributes work to the wrong project (the JSON row's "project").
            format!("  {} {} {} {} by {}{}", word("project"), clock_day_hm(Some(r["at"].as_f64().unwrap_or_default())), word("commit").get(..12).unwrap_or_default(), word("change"), word("author"),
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
    let suspects: Vec<&str> = r.suspects.iter().map(|c| c.0.as_str()).collect();
    let kept = r.kept_by.as_ref().map_or_else(String::new, |why| format!(": {why}"));
    format!("RED {} for {:.0} min, first at {} in job {}: {}{kept}; landed since its last green: {}", r.test, (now - s(r.since_ms)) / 60.0,
        r.first_red.as_str().get(..12).unwrap_or_default(), r.job, hunted(r.ended.map(|(end, _)| end), r.guilty.is_some()), suspects.join(" "))
}

/// The job: it looks, and tells the seat of the landing what needs a person, once an hour for each project.
pub(super) struct Watch {
    held: Held,
    pub(super) binds: Binds,
    pub(super) conf: Conf,
    pub(super) room: Option<Arc<dyn RoomPost>>,
    told: HashMap<String, u64>,
    /// By project: the failing lines its authors were last told of, positions taken out.
    lints: HashMap<String, String>,
    /// What the job of a red check printed. None: it did not read.
    log_of: JobLog,
    /// How many looks in a row the front could not sign, and the hour in which that was last told.
    unsigned: (u32, Option<u64>),
    /// By the commit of a refused change that nobody took up again: when its author was told. None: nothing more is owed.
    left: HashMap<Oid, Option<u64>>,
    /// Per `(project, metric)`: consecutive looks over 1.5x of its 7-day baseline and whether this episode was told.
    slow: HashMap<(String, SpeedMetric), SlowState>,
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
}

struct SlowHit {
    recent: f64,
    week: f64,
    since_ms: u64,
    end_ms: u64,
}

fn check_speed_metric(samples: &[(u64, f64)], recent_n: usize, q: f64, now_ms: u64) -> Option<SlowHit> {
    let week: Vec<(u64, f64)> = samples
        .iter()
        .copied()
        .filter(|(at, _)| *at <= now_ms && now_ms.saturating_sub(*at) <= WEEK_MS)
        .collect();
    if week.len() <= recent_n {
        return None;
    }
    let recent = &week[week.len() - recent_n..];
    let week_vals: Vec<f64> = week.iter().map(|(_, v)| *v).collect();
    let recent_vals: Vec<f64> = recent.iter().map(|(_, v)| *v).collect();
    let week_val = pct(&week_vals, q)?;
    let recent_val = pct(&recent_vals, q)?;
    let bar = week_val * SLOW_FACTOR;
    if week_val <= 0.0 || recent_val <= bar {
        return None;
    }
    let since_ms = recent.iter().find(|(_, v)| *v > bar).map_or(recent[0].0, |(at, _)| *at);
    let end_ms = recent.last().map_or(now_ms, |(at, _)| *at);
    Some(SlowHit { recent: recent_val, week: week_val, since_ms, end_ms })
}

/// The failing lines with their positions taken out, so that a line which merely MOVED down the
/// file is not new news: what the check says is the news, not where in the file it says it.
fn told_sig(lines: &str) -> String {
    lines
        .lines()
        .map(|l| l.split(':').filter(|f| !f.chars().all(|c| c.is_ascii_digit())).collect::<Vec<_>>().join(":"))
        .collect::<Vec<_>>()
        .join("\n")
}

type JobLog = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The end of what the job's command printed: where a check says what failed.
fn failing_lines(log: &str) -> String {
    let own: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("fabd-node: ") && !l.starts_with("fab: ")).collect();
    own[own.len().saturating_sub(TOLD_LINES)..].iter().map(|l| l.chars().take(220).collect::<String>()).collect::<Vec<_>>().join("\n")
}

fn job_log(from: &Path) -> JobLog {
    let from = from.to_path_buf();
    Arc::new(move |job| super::projectlands::fab_cli(&from, &["job", "log", job]))
}

/// The refused changes of one project that nobody took up again, each with when it was refused.
struct Left {
    project: String,
    trunk: String,
    changes: Vec<(u64, Change, Refusal)>,
}

/// The lints hold no landing, so a red of them is told once to everybody whose change can have brought it.
struct RedLints {
    project: String,
    first: String,
    /// The NEWEST failed answer's job and commit: where the red stands now. `first` is where
    /// it began, which is a different head once the check has gone red twice on other code.
    job: String,
    newest: String,
    /// What landed since they passed, and whose it is.
    since: Vec<(String, String)>,
}

impl RedLints {
    fn of(project: &str, red: &Option<fleetd_land::lints::RedOwned>) -> Option<Self> {
        let red = red.as_ref()?;
        let since = red.since.iter().map(|(change, author)| (change.0.clone(), author.clone())).collect();
        Some(Self { project: project.to_owned(), first: red.first.to_string(), job: red.newest_job.clone(), newest: red.newest_commit.to_string(), since })
    }
}

impl Watch {
    fn new(held: &Held, binds: &Binds, conf: &Conf, room: Option<Arc<dyn RoomPost>>) -> Self {
        Self { held: Arc::clone(held), binds: binds.clone(), conf: conf.clone(), room, told: HashMap::new(), lints: HashMap::new(), log_of: job_log(&binds.fleet_home), unsigned: (0, None), left: HashMap::new(), slow: HashMap::new() }
    }

    fn round(&mut self, now: f64) -> Result<(), String> {
        let after_ms = ms(self.conf.now().left_after_s);
        let (needs, lints, left, past, speed) = {
            let mut held = hold(&self.held);
            held.look_with(&self.binds.fleet_home, now, Some(after_ms));
            let needs: Vec<_> = held.projects.iter().map(|(name, f)| (name.clone(), f.needs(now))).collect();
            let lints = held.projects.iter().filter_map(|(name, f)| RedLints::of(name, &f.watch.red_lint)).collect();
            let left = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| {
                Left { project: name.clone(), trunk: f.trunk.clone(), changes: f.watch.left.clone() }
            }).collect();
            let past: Vec<_> = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| (name.clone(), f.watch.past.clone())).collect();
            let speed: Vec<_> = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| (name.clone(), f.watch.speed.clone())).collect();
            (needs, lints, left, past, speed)
        };
        let front = needs.is_empty() || self.tell_front(ms(now) / 3_600_000);
        let front = if front { Ok(()) } else { Err("nobody was told that the front can not sign".to_owned()) };
        // Each is told, whatever became of the one before it.
        let all = [front, self.tell(needs, now), self.tell_lints(lints), self.tell_left(left, ms(now), after_ms), self.tell_past(&past, ms(now)), self.tell_speed(speed, now)];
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

    fn tell_left(&mut self, left: Vec<Left>, now_ms: u64, after_ms: u64) -> Result<(), String> {
        let lead = self.landing_seat();
        let mut failed = Vec::new();
        for Left { project, trunk, mut changes } in left {
            changes.retain(|(_, c, _)| match self.left.get(&c.tip) {
                None => true,
                Some(told) => told.is_some_and(|at| now_ms.saturating_sub(at) >= after_ms),
            });
            self.given_up(&mut changes, now_ms);
            if changes.is_empty() {
                continue;
            }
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
                let row = fleetd_land::words::say_left(&trunk, c, why, now_ms.saturating_sub(*at) / 60_000);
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
        let mut failed = Vec::new();
        for RedLints { project, first, job, newest, since } in reds {
            // The NEWEST answer speaks, and the same lines are never told twice: a red stretch
            // that has gone red twice on other code must say the code that stands red now.
            let lines = (self.log_of)(&job).map_or_else(|| "(what it printed did not read)".to_owned(), |log| failing_lines(&log));
            let sig = told_sig(&lines);
            if self.lints.get(&project) == Some(&sig) {
                continue;
            }
            let lead = self.landing_seat();
            let mut seats: Vec<&str> = since.iter().filter_map(|(_, author)| author.split_whitespace().next()).collect();
            if seats.is_empty() {
                seats.push(&lead);
            }
            seats.sort_unstable();
            seats.dedup();
            let landed: Vec<String> = since.iter().map(|(change, author)| format!("{change} of {author}")).collect();
            let landed = if landed.is_empty() { "it has never passed here".to_owned() } else { format!("landed since it passed: {}", landed.join(", ")) };
            let told = |seat: &str| {
                let key = format!("land-lints/{project}/{seat}/{newest}");
                let text = format!("[ACT] @{seat} the check behind main of {project} is red since {first}; newest answer {job} at {newest}. {landed}. If it is yours, cure it in a landing of its own; nothing waits for it and nothing is taken out for it. fab job log {job}\n{lines}");
                (self.binds.tell)(seat, &text, &key).is_ok()
            };
            // One that nobody of that name reads goes to the lead.
            if seats.iter().filter(|s| !told(s)).count() == 0 || told(&lead) {
                self.lints.insert(project, sig);
            } else {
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

    /// Emits one line to the landing engine's owner whenever a speed metric stays over 1.5x its 7-day baseline
    /// for two looks in a row. No per-project setting, no phone push/page.
    fn tell_speed(&mut self, projects: Vec<(String, SpeedSamples)>, now: f64) -> Result<(), String> {
        let now_ms = ms(now);
        let mut failed = Vec::new();
        for (project, samples) in projects {
            let mut due: Vec<(SpeedMetric, SlowHit)> = Vec::new();
            for metric in SpeedMetric::ALL {
                let hit = match metric {
                    SpeedMetric::AskP50 => check_speed_metric(&samples.ask_to_main, LAND_WINDOW, 0.5, now_ms),
                    SpeedMetric::AskP90 => check_speed_metric(&samples.ask_to_main, LAND_WINDOW, 0.9, now_ms),
                    SpeedMetric::RoundMin => check_speed_metric(&samples.rounds, ROUND_WINDOW, 0.5, now_ms),
                    SpeedMetric::RedToOut => check_speed_metric(&samples.red_to_out, OUT_WINDOW, 0.5, now_ms),
                };
                let state = self.slow.entry((project.clone(), metric)).or_default();
                if let Some(hit) = hit {
                    state.streak = state.streak.saturating_add(1);
                    if state.streak >= SLOW_LOOKS && !state.told {
                        due.push((metric, hit));
                    }
                } else {
                    state.streak = 0;
                    state.told = false;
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
            let end_ms = due.iter().map(|(_, h)| h.end_ms).max().unwrap_or(now_ms);
            let (before, since_ver) = samples.version_before_and_since(since_ms, end_ms, now_ms.saturating_sub(WEEK_MS));
            let parts: Vec<String> = due
                .iter()
                .map(|(m, h)| format!("{} {:.1} min (7d {:.1} min)", m.label(), h.recent, h.week))
                .collect();
            let text = format!(
                "@{seat} {project} landing slower: {}; since {}; engine {before} -> {since_ver}",
                parts.join(", "),
                pt(since_ms, now)
            );
            let tags: Vec<&str> = due.iter().map(|(m, _)| m.key()).collect();
            let key = format!("land-speed/{project}/{}/{since_ms}", tags.join("+"));
            if (self.binds.tell)(&seat, &text, &key).is_ok() {
                for (metric, _) in due {
                    if let Some(state) = self.slow.get_mut(&(project.clone(), metric)) {
                        state.told = true;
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
    registry: PathBuf,
}

impl Body for View {
    fn run(&mut self, _: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        let now = secs(SystemTime::now());
        Some(match self.which {
            Which::Main => hold(&self.held).main_lines(args, now),
            Which::Lands if super::projectlands::asks(args) => super::projectlands::answer(args, now, self.conf.now().project_lands_hours, &self.registry, &super::projectlands::fab_cli),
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
        ("lands", Which::Lands, "what landed, from ask to main and from a red test to its cure [--hours H] [--json]; --project P|--all reads another project's lands from fab job records"),
    ] {
        let view = View { held: Arc::clone(held), which, conf: conf.clone(), registry: super::projectlands::registry_path(&binds.fleet_home) };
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
    }

    /// danger: false-green: a red test of main that nobody mends must become a red line, whatever became of its hunt
    #[test]
    fn a_red_test_of_main_rings_after_its_minutes_and_its_cure_ends_it() {
        let home = Home::new("red");
        let held = Held::default();
        home.log(1, &[landed("lane/a", 'a', 'e', 0), answered('a', 'e', "passed", 1), landed("lane/b", 'b', 'a', 2), answered('b', 'a', "failed", 3)]);
        hold(&held).look(&home.0, at(4));
        assert_eq!(hold(&held).main_red(at(4), 20.0).0, Some(true));
        assert!(hold(&held).main_lines(&[], at(4)).unwrap()[0].starts_with("main RED since "));
        // A word that is no project is a TEST name: the open reds answer it by name, with its job and its first red.
        let by_name = hold(&held).main_lines(&["m::it_holds".to_owned()], at(4)).unwrap().join("; ");
        assert!(by_name.starts_with("toy: RED p suite m::it_holds for ") && by_name.contains("job_1") && by_name.contains("lane/b"), "{by_name}");
        // And one no open red matches says so, never "not red": the watch holds no list of test names.
        let unmatched = hold(&held).main_lines(&["no_such_test".to_owned()], at(4)).unwrap_err();
        assert!(unmatched.starts_with("no open red matches no_such_test, main at bbbbbbbbbbbb"), "{unmatched}");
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
        assert_eq!(hold(&held).main_lines(&[], at(34)).unwrap()[1], "over 24h: red 30 min in 1 episode(s), unknown 0 min, covered 34 of 1440 min");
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
        watch.log_of = Arc::new(|job| Some(format!("fabd-node: noise\nsrc/x.rs:1:2: warning: unused in {job}\n")));
        watch.round(at(6)).unwrap();
        let first = hold(&held).main_lines(&[], at(6)).unwrap().remove(0);
        assert!(first.starts_with("main RED since ") && first.contains("job_b2") && first.contains("since bbbbbbbbbbbb"), "{first}");
        let facts: Value = serde_json::from_str(&hold(&held).main_lines(&["--json".to_owned()], at(6)).unwrap()[0]).unwrap();
        assert_eq!((&facts[0]["state"], &facts[0]["tests"], &facts[0]["check"], &facts[0]["line"]), (&json!("red"), &json!(0), &json!(true), &json!(first)), "{facts}");
        assert!(facts[0]["since"].as_f64().is_some_and(|t| t < at(6)), "{facts}");

        home.log(12, &[landed("lane/c", 'c', 'b', 7), answered('c', 'b', "passed", 8), lints('c', 'b', "failed", "job_c", 8)]);
        watch.round(at(9)).unwrap();
        // Bound the value, never the guard: a guard held while an assertion fails would take the sink's
        // lock a second time inside `Debug`, and the test would hang instead of failing.
        let told = hold(&told).clone();
        // The red moved to job_c, so this is new news and is told again: once per answer, never once ever.
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].contains("src/x.rs:1:2: warning: unused in job_b2") && !told[0].contains("noise"), "{}", told[0]);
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
        assert_eq!(first, "main green at bbbbbbbbbbbb: no test of toy is red, 1 of 2 have answered there; no whole round has ended yet", "{first}");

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
        assert!(first.starts_with("main green at bbbbbbbbbbbb: no test of toy is red, 2 of 2 have answered there; whole round last ended at bbbbbbbbbbbb ("), "{first}");
        assert!(first.ends_with("): green"), "{first}");
        assert!(first.contains(" PT"), "{first}");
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

    /// danger: stuck: a change waits for a reader, its author is gone, and nobody ever hears of it
    #[test]
    fn a_refused_change_that_nobody_takes_up_is_told_once() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-stand-left-{}", std::process::id()));
        let dir = root.join(fleetd_land::desk::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("toy.jsonl");
        let asked = |seq: u64, id: &str, c: char| json!({"seq": seq, "at_ms": 1, "event": {"asked": {"id": id, "project": "toy", "author": "ann", "author_family": "red", "tip": c.to_string().repeat(40), "base": "d".repeat(40), "asked_at_ms": 1, "read": null}}});
        let refused = |seq: u64, id: &str| json!({"seq": seq, "at_ms": 1, "event": {"refused": {"change": id, "author": "ann", "why": {"read_first": ["guard"]}}}});
        // The author of the second one came back.
        let rows = [asked(1, "gone", 'a'), refused(2, "gone"), asked(3, "back", 'b'), refused(4, "back"), asked(5, "back", 'c')];
        std::fs::write(&log, rows.map(|r| r.to_string() + "\n").concat()).unwrap();
        std::fs::write(dir.join("toy.json"), json!({"log": log, "project": {
            "name": "toy", "url": "", "trunk": "t", "secrets": [], "types": [], "test": [], "parts": [], "tests": [], "door_core_ms": 1, "chosen_core_ms": 1
        }}).to_string()).unwrap();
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
        let dir = root.join(fleetd_land::desk::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let rung = |repo: Option<&Path>, tip: &str| {
            // Each tip has a log of its own: one written over at the same length reads as the one before it.
            let log = dir.join(format!("toy-{}.jsonl", &tip[..1]));
            let by = "ann (by hand, the name is not proved)";
            let rows = [json!({"seq": 1, "at_ms": 1000, "event": {"asked": {"id": lane, "project": "toy", "author": by, "author_family": "red", "tip": tip, "base": "d".repeat(40), "asked_at_ms": 1000, "read": null}}}),
                json!({"seq": 2, "at_ms": 1000, "event": {"refused": {"change": lane, "author": by, "why": {"read_first": ["guard"]}}}})];
            std::fs::write(&log, rows.map(|r| format!("{r}\n")).concat()).unwrap();
            std::fs::write(dir.join("toy.json"), json!({"log": log, "project": {
                "name": "toy", "url": "", "trunk": "t", "secrets": [], "types": [], "test": [], "parts": [], "tests": [], "door_core_ms": 1, "chosen_core_ms": 1
            }}).to_string()).unwrap();
            let heard = Arc::new(Mutex::new(Vec::new()));
            let told = Arc::clone(&heard);
            let binds = Binds { tell: Arc::new(move |_: &str, t: &str, _: &str| { hold(&told).push(t.to_owned()); Ok(()) }), ..binds_of(&root) };
            let conf = Conf { measured: repo.map(|r| r.display().to_string()), ..Conf::read(&|_| None) };
            Watch::new(&Held::default(), &binds, &conf, None).round(6_000.0).unwrap();
            let heard = hold(&heard);
            heard.iter().any(|t| t.contains(&format!("({tip})")))
        };
        assert!(rung(None, &old), "no checkout, so no receipt: it is told of");
        assert!(!rung(Some(&repo), &old), "a tip its author gave up is told of");
        assert!(rung(Some(&repo), &newer), "a newer tip of the lane is silent");
    }

    #[test]
    fn land_watch_reads_only_what_is_new_and_caches_project_json() {
        let home = Home::new("rchar-14093");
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

        // Use a clock past the 2 s racy-clean window relative to freshly created files (no sleep).
        let base_ms = (secs(SystemTime::now()) as u64 + 60) * 1_000;
        let at_base = |min: u64| s(base_ms + min * MIN);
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

        let held = Held::default();
        // 1) The watch reads the log itself, whoever else has read it.
        hold(&held).look(&home.0, at_base(25));
        let still_reading = hold(&held).still(at_base(25));
        assert_eq!(still_reading.0, Some(true), "watch must see healthy beats: {still_reading:?}");
        let main_line = hold(&held).main_lines(&[], at_base(25)).unwrap();
        assert!(main_line[0].contains("main green at aaaaaaaaaaaa"), "{main_line:?}");

        // 2) Five warm unchanged ticks (spanning past OWES_MS = 10 min) must NOT re-read toy.json or toy.beats.json.
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for step in 0..5u64 {
            hold(&held).look(&home.0, at_base(26 + step * 3));
        }
        let warm_unchanged_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r1);
        assert!(
            warm_unchanged_read < 32 * 1024,
            "5 warm unchanged land-watch ticks read {warm_unchanged_read} B (expected < 32 KiB; project json is {} B)",
            settings_bytes.len()
        );

        // 3) After ~500 KiB more, the next look reads what is new and not the log again.
        let next_seq = rows.len() as u64 + 1;
        let more: Vec<(u64, Value)> = (0..480u64).map(|i| beat_of("behind", &pad, 41 + (i / 100))).collect();
        write_rows(next_seq, &more);
        let added = std::fs::metadata(&log_path).unwrap().len() - log_len;
        let r2 = fleetd_infra::proc::thread_read_bytes().unwrap();
        hold(&held).look(&home.0, at_base(47));
        let delta_read = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r2);
        assert!(delta_read < added + 600 * 1024 && delta_read < log_len, "land-watch tick read {delta_read} B for {added} B new in a log of {log_len} B");

        // 4) Invalidation: mutating toy.json must immediately surface the starts() refusal without waiting.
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
            let pushed: Arc<Mutex<Vec<String>>> = Arc::default();
            let (s_told, s_push) = (Arc::clone(&told), Arc::clone(&pushed));
            let binds = Binds {
                tell: Arc::new(move |seat, text, key| {
                    if key.starts_with("land-speed/") {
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
            (Watch::new(&Held::default(), &binds, &Conf::read(&|_| None), None), told, pushed)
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
        let (mut watch_a, told_a, push_a) = mk_watch(&home_a);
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
        let (mut watch_b, told_b, push_b) = mk_watch(&home_b);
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
        let (mut watch_c, told_c, _) = mk_watch(&home_c);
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
    }
}
