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
use fleetd_infra::time::Zone;
use fleetd_land::answered::Now;
use fleetd_land::behind::{self, Tally};
use fleetd_land::desk::{branch_of, seat_of};
use fleetd_land::engine::Still;
use fleetd_land::heads::{hunted, OpenRed, Reds};
use fleetd_land::kinds::{Change, Fault, Oid, Refusal};
use fleetd_land::lands::Lands;
use fleetd_land::project::Kept;
use fleetd_land::lints::Lints;
use fleetd_land::log::{Ended, Entry, Event, Tail};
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

pub type Held = Arc<Mutex<Stands>>;

/// What the watch holds of every project whose settings lie beside a log.
#[derive(Debug, Default)]
pub struct Stands {
    looked: Option<f64>,
    projects: BTreeMap<String, Follow>,
}

#[derive(Debug, Default)]
struct Follow {
    tail: Tail,
    beats: Still,
    reds: Reds,
    lints: Lints,
    lands: Lands,
    past: super::past::Pushes,
    /// When its rows begin and end, and between which two nothing was written for QUIET_S.
    from: Option<u64>,
    to: u64,
    quiet: Vec<(u64, u64)>,
    trunk: String,
    /// What was asked, landed, was refused and read, and is no answer of a test.
    changes: Vec<Entry>,
    /// The answers that hold on the head now, folded row by row as they come.
    now: Now,
    /// The last round of tests behind that ended: when, its word, and how many it asked and answered.
    round: Option<(u64, Tally, Ended)>,
    /// What the way out owed, and when that was looked up.
    owes: (u64, Vec<String>),
    /// Why its settings or its log did not read at the last look.
    why: Option<String>,
    /// Why no engine could start there, where something stands still.
    refused: Option<String>,
}

impl Follow {
    fn look(&mut self, settings: &Path, now_ms: u64) {
        self.why = self.read(settings, now_ms).err().map(|Fault(why)| format!("RED: {why}"));
    }

    fn read(&mut self, settings: &Path, now_ms: u64) -> Result<(), Fault> {
        let kept = Kept::read(settings)?;
        let (anew, rows) = self.tail.rows(&kept.log)?;
        if anew {
            *self = Self { tail: std::mem::take(&mut self.tail), ..Self::default() };
        }
        for row in &rows {
            self.from.get_or_insert(row.at_ms);
            if self.to > 0 && s(row.at_ms) - s(self.to) > QUIET_S {
                self.quiet.push((self.to, row.at_ms));
            }
            self.to = row.at_ms;
            if let Event::Beat { part, did, ended: Some(ended), .. } = &row.event {
                if part == behind::PART {
                    if let Some(t) = behind::tally(did) {
                        self.round = Some((row.at_ms, t, *ended));
                    }
                }
            }
        }
        rows.iter().for_each(|row| self.beats.take(row));
        self.reds.read(&rows);
        self.lints.read(&rows);
        self.past.read(&rows);
        self.changes.extend(rows.iter().filter(|e| matches!(e.event, Event::Asked(_) | Event::Landed(_) | Event::Refused { .. } | Event::Through { .. } | Event::Read { .. })).cloned());
        self.now.read(&rows);
        self.lands.add(rows);
        self.trunk = kept.project.trunk;
        if anew || now_ms.saturating_sub(self.owes.0) >= OWES_MS {
            self.owes = (now_ms, owes(&kept.log, now_ms)?);
        }
        Ok(())
    }

    /// Of the last day, in whole minutes: red, neither red nor known, and covered by the log at all.
    fn day(&self, now: f64) -> [u64; 3] {
        let (end, day) = (ms(now), ms(now - DAY_S));
        let begin = self.from.map_or(end, |from| from.max(day));
        let minutes = |mut spans: Vec<(u64, u64)>| {
            spans.sort_unstable();
            let (mut sum, mut at) = (0, begin);
            for (from, to) in spans {
                sum += to.min(end).saturating_sub(from.max(at));
                at = at.max(to);
            }
            sum / 60_000
        };
        let mut red = self.reds.mended().to_vec();
        red.extend(self.reds.open().iter().map(|r| (r.since_ms, end)));
        let mut both = [red.clone(), self.quiet.clone()].concat();
        if now - s(self.to) > QUIET_S {
            both.push((self.to, end));
        }
        let red = minutes(red);
        [red, minutes(both) - red, end.saturating_sub(begin) / 60_000]
    }

    fn still(&self, now: f64) -> Vec<String> {
        let mut still = self.why.as_ref().map_or_else(|| self.beats.lines(ms(now)), |why| vec![why.clone()]);
        // No fault by itself, but it can be why a part seems to stand still.
        if !still.is_empty() {
            still.extend(self.tail.strange());
            still.splice(0..0, self.refused.clone());
        }
        still
    }

    /// What somebody has to be told of it: what stands still, and what its way out owes though it goes round.
    fn needs(&self, now: f64) -> Vec<String> {
        [self.still(now), self.owes.1.clone()].concat()
    }

    /// The rest of the green line: how many of the head's listed tests have an answer that holds
    /// there, and how the last whole round of tests behind ended. "Green" is no test red; this says
    /// how much of the head is actually answered, so a head with half its answers never reads whole.
    fn green_said(&self, now: f64) -> String {
        let answered = match self.now.stand() {
            Some(stand) => format!(", {} of {} have answered there", stand.tests - stand.red.len() - stand.open.len(), stand.tests),
            None => ", its tests are not listed yet".to_owned(),
        };
        let round = match &self.round {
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

/// What the way out of a log owes for an hour.
fn owes(log: &Path, now_ms: u64) -> Result<Vec<String>, Fault> {
    let (mut owes, silent) = fleetd_land::heads::late_and_silent(log, now_ms, RED_LIES_MS)?;
    let left: Vec<_> = silent.into_iter().filter(|s| s.part == "take out").collect();
    if let Some(oldest) = left.iter().min_by_key(|s| s.since_ms) {
        owes.push(format!("RED: {} reds of main have no hunt, the oldest for {} min: {}", left.len(), now_ms.saturating_sub(oldest.since_ms) / 60_000, oldest.why));
    }
    Ok(owes)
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
    fn look(&mut self, fleet_home: &Path, now: f64) {
        let kept = std::fs::read_dir(fleet_home.join(fleetd_land::desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
        let mut before = std::mem::take(&mut self.projects);
        for path in kept.filter(|p| p.extension().is_some_and(|x| x == "json")) {
            // Another program's file has no project in it; one that names a project and does not read is a stand-still.
            let names = std::fs::read(&path) // fail-open-allow: one that does not read goes on to be named below
                .ok().and_then(|t| serde_json::from_slice::<Value>(&t).ok()).is_none_or(|v| v.get("project").is_some());
            if !names {
                continue;
            }
            let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let mut follow = before.remove(&name).unwrap_or_default();
            follow.look(&path, ms(now));
            follow.refused = None;
            if !follow.still(now).is_empty() {
                follow.refused = crate::land::stand::starts(fleet_home, &name).err().map(|why| format!("RED: no engine can start here: {}", why.0));
            }
            self.projects.insert(name, follow);
        }
        // One that has landed here before; the settings also name projects that never do in this home.
        for name in crate::land::stand::names(fleet_home) {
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
        let lines: Vec<String> = self.projects.iter().flat_map(|(name, f)| f.still(now).into_iter().map(move |l| format!("{name}: {l}"))).collect();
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
            let of = f.reds.open();
            old.extend(of.iter().filter(|r| now - s(r.since_ms) >= after_min * 60.0).map(|r| format!("{name}: {}", red_line(r, now))));
        }
        if old.is_empty() {
            return (Some(true), format!("no test is red on main for {after_min:.0} min"));
        }
        (Some(false), format!("nobody mended {} red test(s) of main: {}", old.len(), old.join("; ")))
    }

    /// `fleet q main [PROJECT]`: the worst project first.
    fn main_lines(&self, args: &[String], now: f64) -> Result<Vec<String>, String> {
        if let Some(why) = self.asleep(now) {
            return Err(format!("main UNKNOWN: {why}"));
        }
        let mut said = Vec::new();
        for (name, f) in self.projects.iter().filter(|(name, _)| args.is_empty() || args.contains(name)) {
            // The head is the newest commit that landed, an undo's too: `lands` keeps no landing of
            // its own for one, and the answers said of it are of that commit.
            let head = f.now.commit().map_or_else(
                || f.lands.landed.last().map_or("a main where nothing has landed yet", |l| l.commit.as_str().get(..12).unwrap_or_default()),
                |c| c.as_str().get(..12).unwrap_or_default(),
            );
            let (still, mut reds) = (f.still(now), f.reds.open());
            reds.sort_by_key(|r| r.since_ms);
            let check = f.lints.red().map(|r| {
                let at = r.first.as_str().get(..12).unwrap_or_default();
                (r.since_ms, format!("the check behind main of {name} is RED since {at}, in job {}", r.job))
            });
            let since = |at_ms: u64| format!("main RED since {} ({:.0} min)", clock_day_hm(Some(s(at_ms))), (now - s(at_ms)) / 60.0);
            let first = match reds.first() {
                Some(red) => (0, format!("{}: {} test(s) of {name}, main at {head}", since(red.since_ms), reds.len())),
                None if check.is_some() => check.as_ref().map(|(at_ms, said)| (0, format!("{}: no test of {name} is red, but {said}; main at {head}", since(*at_ms)))).unwrap_or_default(),
                None if still.is_empty() => (2, format!("main green at {head}: no test of {name} is red{}", f.green_said(now))),
                None => (1, format!("main UNKNOWN at {head}: the landing system of {name} stands still, so nothing tests it")),
            };
            let [red, unknown, covered] = f.day(now);
            let recent = f.reds.mended().iter().filter(|(_, to)| s(*to) >= now - DAY_S).count() + reds.len();
            let day = format!("over 24h: red {red} min in {recent} episode(s), unknown {unknown} min, covered {covered} of 1440 min");
            // Beside red tests it has a line of its own.
            let check = check.filter(|_| !reds.is_empty()).map(|(_, said)| said);
            let more = still.into_iter().chain(reds.iter().map(|r| red_line(r, now))).chain(check).map(|l| format!("  {l}"));
            said.push((first, std::iter::once(day).chain(more).collect::<Vec<_>>()));
        }
        if said.is_empty() {
            return Err("main UNKNOWN: no landing system stands here for that".into());
        }
        said.sort_by_key(|((rank, _), _)| *rank);
        Ok(said.into_iter().flat_map(|((_, first), more)| std::iter::once(first).chain(more)).collect())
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
            for l in f.lands.landed.iter().filter(|l| s(l.at_ms) >= from) {
                landed += 1;
                judged += usize::from(f.reds.judged(&l.commit));
                out += usize::from(l.out.is_some());
                let min = l.asked.as_ref().map(|(_, at)| (s(l.at_ms) - s(*at)).max(0.0) / 60.0);
                pushed += usize::from(min.is_none());
                took.extend(min);
                rows.push((l.at_ms, json!({"project": name, "at": s(l.at_ms), "commit": l.commit, "change": l.change, "author": l.author, "took_min": min, "out": l.out})));
            }
            open += f.reds.open().len();
            mended.extend(f.reds.mended().iter().filter(|(_, to)| s(*to) >= from).map(|(since, to)| (s(*to) - s(*since)).max(0.0) / 60.0));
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
        let of = self.projects.values().flat_map(|f| f.reds.shaky());
        of.map(|(test, commit, at)| fleetd_bones::threads::Flaked { test: test.to_string(), sha: commit.to_string(), at: s(at) }).collect()
    }

    /// What was handed in and has no answer yet, for `fleet q waits`.
    pub fn waits(&self, now: f64) -> Result<Vec<Value>, String> {
        self.asleep(now).map_or_else(|| {
            Ok(self.projects.values().flat_map(|f| f.lands.waits()).map(|(branch, at)| json!({"lane": branch, "state": "handed in", "age_s": now - s(at)})).collect())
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
    /// By project: the first head of the red lints that its authors were told of.
    lints: HashMap<String, String>,
    /// What the job of a red check printed. None: it did not read.
    log_of: JobLog,
    /// How many looks in a row the front could not sign, and the hour in which that was last told.
    unsigned: (u32, Option<u64>),
    /// By the commit of a refused change that nobody took up again: when its author was told. None: nothing more is owed.
    left: HashMap<Oid, Option<u64>>,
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
    job: String,
    /// What landed since they passed, and whose it is.
    since: Vec<(String, String)>,
}

impl RedLints {
    fn of(project: &str, lints: &Lints) -> Option<Self> {
        let red = lints.red()?;
        let since = red.since.iter().map(|l| (l.change.0.clone(), l.author.clone())).collect();
        Some(Self { project: project.to_owned(), first: red.first.to_string(), job: red.job.to_owned(), since })
    }
}

impl Watch {
    fn new(held: &Held, binds: &Binds, conf: &Conf, room: Option<Arc<dyn RoomPost>>) -> Self {
        Self { held: Arc::clone(held), binds: binds.clone(), conf: conf.clone(), room, told: HashMap::new(), lints: HashMap::new(), log_of: job_log(&binds.fleet_home), unsigned: (0, None), left: HashMap::new() }
    }

    fn round(&mut self, now: f64) -> Result<(), String> {
        let after_ms = ms(self.conf.now().left_after_s);
        let (needs, lints, left, past) = {
            let mut held = hold(&self.held);
            held.look(&self.binds.fleet_home, now);
            let needs: Vec<_> = held.projects.iter().map(|(name, f)| (name.clone(), f.needs(now))).collect();
            let lints = held.projects.iter().filter_map(|(name, f)| RedLints::of(name, &f.lints)).collect();
            let left = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| {
                let left = fleetd_land::watch::left(&f.changes, ms(now), after_ms).into_iter();
                Left { project: name.clone(), trunk: f.trunk.clone(), changes: left.map(|(at, c, why)| (at, c.clone(), why.clone())).collect() }
            }).collect();
            let past: Vec<_> = held.projects.iter().filter(|(_, f)| f.why.is_none()).map(|(name, f)| (name.clone(), f.past.of.clone())).collect();
            (needs, lints, left, past)
        };
        let front = needs.is_empty() || self.tell_front(ms(now) / 3_600_000);
        let front = if front { Ok(()) } else { Err("nobody was told that the front can not sign".to_owned()) };
        // Each is told, whatever became of the one before it.
        let all = [front, self.tell(needs, now), self.tell_lints(lints), self.tell_left(left, ms(now), after_ms), self.tell_past(&past, ms(now))];
        let failed: Vec<String> = all.into_iter().filter_map(Result::err).collect();
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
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
        let seat = super::escalation(&self.binds.fab_home).unwrap_or_default();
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
        let lead = super::escalation(&self.binds.fab_home).unwrap_or_default();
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
        for RedLints { project, first, job, since } in reds {
            if self.lints.get(&project) == Some(&first) {
                continue;
            }
            let lead = super::escalation(&self.binds.fab_home).unwrap_or_default();
            let mut seats: Vec<&str> = since.iter().filter_map(|(_, author)| author.split_whitespace().next()).collect();
            if seats.is_empty() {
                seats.push(&lead);
            }
            seats.sort_unstable();
            seats.dedup();
            let landed: Vec<String> = since.iter().map(|(change, author)| format!("{change} of {author}")).collect();
            let landed = if landed.is_empty() { "it has never passed here".to_owned() } else { format!("landed since it passed: {}", landed.join(", ")) };
            let lines = (self.log_of)(&job).map_or_else(|| "(what it printed did not read)".to_owned(), |log| failing_lines(&log));
            let told = |seat: &str| {
                let key = format!("land-lints/{project}/{seat}/{first}");
                let text = format!("[ACT] @{seat} the check behind main of {project} is red since {first}. {landed}. If it is yours, cure it in a landing of its own; nothing waits for it and nothing is taken out for it. fab job log {job}\n{lines}");
                (self.binds.tell)(seat, &text, &key).is_ok()
            };
            // One that nobody of that name reads goes to the lead.
            if seats.iter().filter(|s| !told(s)).count() == 0 || told(&lead) {
                self.lints.insert(project, first);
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
            let seat = super::escalation(&self.binds.fab_home).unwrap_or_default();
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
        ("main", Which::Main, "whether a test is red on main, since when, and what stands still in the landing [PROJECT]"),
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
            std::fs::write(dir.join("toy.json"), json!({"project": project, "log": dir.join("toy.jsonl")}).to_string()).unwrap();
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
        assert!(["enter", "behind", "take_out", "line"].iter().all(|part| said.contains(part)), "{said}");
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

        home.log(12, &[landed("lane/c", 'c', 'b', 7), answered('c', 'b', "passed", 8), lints('c', 'b', "failed", "job_c", 8)]);
        watch.round(at(9)).unwrap();
        let told = hold(&told);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("src/x.rs:1:2: warning: unused in job_b2") && !told[0].contains("noise"), "{}", told[0]);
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
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let sink = Arc::clone(&told);
        let binds = Binds {
            tell: Arc::new(move |seat: &str, _text: &str, key: &str| {
                if key.starts_with("land-lints/") {
                    hold(&sink).push((seat.to_owned(), key.to_owned()));
                }
                Ok(())
            }),
            ..binds_of(&home.0)
        };
        let mut watch = Watch::new(&held, &binds, &Conf::read(&|_| None), None);
        watch.log_of = Arc::new(|_| Some("src/x.rs:1:2: warning: unused\n".to_owned()));
        watch.round(at(6)).unwrap();
        let rows = hold(&told);
        assert_eq!(rows.len(), 2, "both authors must be told: {rows:?}");
        assert_ne!(
            rows[0].1, rows[1].1,
            "distinct DM seats must not share one operation key (collides keyed_id across DM lanes): {rows:?}"
        );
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
            let log = dir.join("toy.jsonl");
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
}
