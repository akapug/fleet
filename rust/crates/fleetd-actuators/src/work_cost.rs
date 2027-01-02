//! What the machines spend for each change that lands: three numbers with limits and one beside them, kept in the score snapshot's `costs`
//! (score.rs) and read once an hour by the scoreboard tick from records that already exist. Nothing here starts, stops or
//! judges a landing: a number past its limit is a page (fleetd-front fab_alarm.rs with_costs), never a refusal.
//!
//! What the record cannot say is None and named in `unknown`, never 0. A limit starts at the median of its first days, moves only
//! down by itself, and never from a window whose CPU was read for a smaller share of the jobs than the limit's own: a meter
//! that breaks would look like a saving. A saved day, a saved limit or a saved suite row of no unit of today's is kept for
//! display and read for no limit: the limit is made anew from its first good days, as when there are none.

use crate::score::{git, registry_entry, Setting};
use crate::suite_cost::{self, median, Reason, Run};
use fleetd_land::kinds::{Answer, Check};
use fleetd_land::log::{Entry, Event};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

const HOUR: f64 = 3600.0;
const DAY: f64 = 86400.0;
/// A pass this soon after the last reading keeps it: the record is read at most once an hour, whoever asks.
const FRESH_S: f64 = 50.0 * 60.0;
/// How long after a past window the jobs asked in it are looked for among those that ended later.
const LATE_ANSWER_S: f64 = 6.0 * HOUR;
/// The fewest measured days a first limit is the median of.
const FIRST_DAYS: usize = 3;
/// The readings in a row over the limit before a page.
const HOLD_READINGS: u64 = 2;
/// How long after a breach began the second page goes: its third day.
const THIRD_DAY_S: f64 = 2.0 * DAY;
/// Daily readings kept of the reader's own.
const DAYS_KEPT: usize = 60;
/// Parts kept by name in a reading; the rest are summed.
const PARTS_KEPT: usize = 16;
const REST: &str = "everything smaller";
/// The share of thrown-away runs whose CPU must be read before the share of wasted work can make a limit.
const THROWN_READ_MIN: f64 = 0.9;

/// The fewest landings in a window a cost per landing is said of: under it one dear change is the whole number.
const MIN_LANDINGS: f64 = 20.0;
/// The least share of the jobs whose CPU must be read: under half, the unread ones are the answer.
const MIN_COVERAGE: f64 = 0.5;
/// The own days read since a limit was set before it may move down: a week, so a quiet weekend moves nothing.
const TIGHTEN_DAYS: usize = 7;
/// How far past its limit a number pages: nodes differ by less than this from day to day.
const SLACK: f64 = 1.2;

/// Each number: its key, what it is in words, its unit.
const NUMBERS: [(&str, &str, &str); 4] = [
    ("door_per_landing", "the landing system's core-hours per landed change, as each box used it", "core-h"),
    ("used_per_landing", "every job's core-hours per landed change, as used", "core-h"),
    ("bought_nothing", "share of core-hours that bought nothing", "%"),
    ("waiting_per_landing", "hours with a job open per landed change", "h"),
];

/// Where the records are, bound by the tick.
#[derive(Clone, Debug)]
pub struct Sources {
    /// fabd's state directory (its fabd.sqlite3).
    pub fabd_state: PathBuf,
    /// The key a job's record stands under in its spec there.
    pub record_key: &'static str,
    /// The folder of the landing logs.
    pub logs: PathBuf,
}

/// The scoreboard.cost.* settings.
#[derive(Clone, Debug)]
pub struct Dials {
    pub project: String,
    pub part_seats: Map<String, Value>,
    pub suites: Map<String, Value>,
}

impl Dials {
    pub fn of(setting: Setting) -> Dials {
        let get = |k: &str| setting(&format!("scoreboard.cost.{k}"));
        let text = |k: &str, d: &str| get(k).and_then(|v| v.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty()).unwrap_or_else(|| d.to_owned());
        let map = |k: &str| serde_json::from_str::<Value>(&text(k, "{}")).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        Dials {
            project: text("project", "fleet"),
            part_seats: map("part_seats"),
            suites: serde_json::from_str::<Value>(&text("suites", "{\"fleet\":{}}")).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default(),
        }
    }

    /// Who is paged for this part, or for a warning's key: the longest start of its name that `part_seats` holds.
    fn seat_of(&self, part: &str) -> Option<&str> {
        self.part_seats.iter().filter(|(p, _)| part.starts_with(p.as_str())).max_by_key(|(p, _)| p.len())?.1.as_str()
    }
}

/// One number over one window. `value` None is UNKNOWN; `parts` are in the number's own unit and sum to it. With `no_limit`
/// (its reason) the value is shown and its day makes no limit. `coverage` is of its own readings, None where it is the window's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Num {
    pub value: Option<f64>,
    pub parts: BTreeMap<String, f64>,
    pub unknown: Vec<String>,
    pub by_kind: Value,
    pub no_limit: Option<String>,
    pub coverage: Option<f64>,
}

impl Num {
    fn to_json(&self) -> Value {
        json!({"value": self.value.map(r3), "parts": self.parts.iter().map(|(k, v)| (k.clone(), json!(r3(*v)))).collect::<Map<_, _>>(),
            "unknown": self.unknown, "by_kind": self.by_kind, "no_limit": self.no_limit, "coverage": self.coverage})
    }

    fn of_json(v: &Value) -> Num {
        Num {
            value: v["value"].as_f64(),
            parts: parts_of(&v["parts"]),
            unknown: v["unknown"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
            by_kind: v["by_kind"].clone(),
            no_limit: v["no_limit"].as_str().map(str::to_owned),
            coverage: v["coverage"].as_f64(),
        }
    }
}

fn r3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn parts_of(v: &Value) -> BTreeMap<String, f64> {
    v.as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect()
}

/// The largest parts by name, the rest in one.
fn kept(parts: BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    if parts.len() <= PARTS_KEPT {
        return parts;
    }
    let mut by: Vec<(String, f64)> = parts.into_iter().collect();
    by.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let rest: f64 = by.split_off(PARTS_KEPT).into_iter().map(|(_, v)| v).sum();
    let mut out: BTreeMap<String, f64> = by.into_iter().collect();
    *out.entry(REST.to_owned()).or_default() += rest;
    out
}

/// The parts of a job's spec this reads, the job's record under `Reads`' key among them; the rest is walked past, never built.
#[derive(Default)]
struct Spec {
    tree: Option<String>,
    argv: Value,
    input: Value,
    record: Record,
}

/// Decodes a [`Spec`] whose job record stands under this key.
struct Reads<'a>(&'a str);

impl<'de> serde::de::Visitor<'de> for Reads<'_> {
    type Value = Spec;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a job's spec")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Spec, A::Error> {
        let mut spec = Spec::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            match key.as_ref() {
                "tree" => spec.tree = map.next_value()?,
                "argv" => spec.argv = map.next_value()?,
                "input" => spec.input = map.next_value()?,
                k if k == self.0 => spec.record = map.next_value::<Option<Record>>()?.unwrap_or_default(),
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(spec)
    }
}

fn spec_of(bytes: &[u8], record_key: &str) -> Option<Spec> {
    use serde::Deserializer as _;
    serde_json::Deserializer::from_slice(bytes).deserialize_map(Reads(record_key)).ok()
}

#[derive(Deserialize, Default)]
struct Record {
    assigned_host: Option<String>,
    cpu_s: Option<f64>,
    family: Option<String>,
    created_ms: Option<f64>,
    #[serde(default)]
    serves: Option<Serves>,
    #[serde(default)]
    work_kind: Option<Kind>,
    #[serde(default)]
    kind_use: Option<Used>,
}

#[derive(Deserialize, Default)]
struct Used {
    #[serde(default)]
    steps: Vec<Step>,
}

#[derive(Deserialize, Default)]
struct Step {
    kind: Option<String>,
    used_core_s: Option<f64>,
}

#[derive(Deserialize, Default)]
struct Serves {
    seat: Option<String>,
    session: Option<String>,
}

#[derive(Deserialize, Default)]
struct Kind {
    kind: Option<String>,
}

/// One finished job, as the numbers need it.
#[derive(Clone, Debug, Default)]
pub struct Job {
    pub id: String,
    /// It is a job of the project the numbers are about.
    pub ours: bool,
    pub ran: bool,
    pub cpu_h: Option<f64>,
    pub state: String,
    pub exit: Option<i64>,
    pub reason: String,
    pub finished: f64,
    /// Its tree, command and input; None when the record names no tree.
    pub key: Option<u64>,
    pub family: String,
    pub asked: Option<f64>,
    pub seat: Option<String>,
    pub session: Option<String>,
    pub kind: Option<String>,
    pub node: String,
    /// The suite of its project it is a run of (`scoreboard.cost.suites`).
    pub suite: Option<String>,
    /// What its compiling used; None when it named no steps.
    pub compile_h: Option<f64>,
}

impl Job {
    /// The run ended with an answer about its tree: green, or red by its own exit.
    fn judged(&self) -> bool {
        let cut = ["WALL_EXCEEDED", "SILENT", "CLIENT_LOST"].iter().any(|w| self.reason.starts_with(w));
        !cut && match self.state.as_str() {
            "SUCCEEDED" => true,
            "FAILED" => self.exit.is_some_and(|c| c >= 0),
            _ => false,
        }
    }

    /// Why a run with no answer has none.
    fn thrown(&self) -> &'static str {
        if self.reason.starts_with("CLIENT_LOST") || self.reason.contains("submitting client") {
            "thrown away: its asker left"
        } else if self.reason.starts_with("superseded") {
            "thrown away: a newer push"
        } else if self.state == "CANCELLED" {
            "thrown away: called off"
        } else {
            "thrown away: cut or lost"
        }
    }
}

/// One answer of the landing system, as its log holds it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Checked {
    pub at: f64,
    pub job: String,
    /// What it was: [`SCAN`], [`TYPES`], [`TESTS`] or [`LINTS`].
    pub what: &'static str,
    pub node: String,
    /// None: it left no CPU reading.
    pub cpu_h: Option<f64>,
    /// The test that failed.
    pub red: Option<String>,
}

const SCAN: &str = "the scan for secrets";
const TYPES: &str = "the type check";
const TESTS: &str = "the tests behind it";
const LINTS: &str = "the lints behind it";

/// What a landing's log says of its checks and of when it landed something.
fn checked_push(row: &Entry, out: &mut Vec<Checked>, landed: &mut Vec<f64>) {
    let at = row.at_ms as f64 / 1000.0;
    match &row.event {
        Event::Answered(_) | Event::PassedBatch(_) => row.event.for_each_proof(|p| {
            let what = match p.check {
                Check::Secrets => SCAN,
                Check::Types(_) => TYPES,
                Check::Test(_) => TESTS,
                Check::Lints => LINTS,
            };
            let red = match &p.check {
                Check::Test(test) if p.answer == Answer::Failed => Some(test.to_string()),
                _ => None,
            };
            out.push(Checked {
                at,
                job: p.job.clone(),
                what,
                node: p.runner.clone(),
                cpu_h: (p.core_ms > 0).then(|| p.core_ms as f64 / 1000.0 / HOUR),
                red,
            });
        }),
        Event::Landed(l) if l.undoes.is_none() => landed.push(at),
        _ => {}
    }
}

#[cfg(test)]
fn checked(rows: &[Entry]) -> (Vec<Checked>, Vec<f64>) {
    let (mut out, mut landed) = (Vec::new(), Vec::new());
    for row in rows {
        checked_push(row, &mut out, &mut landed);
    }
    (out, landed)
}

/// Everything one window's numbers are made of.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub jobs: Vec<Job>,
    /// The jobs of the landing system, and what each was.
    pub checks: HashMap<String, &'static str>,
    /// The landing system's own cost ([`door`]), not yet over what it landed.
    pub door: Num,
    /// The changes it landed.
    pub landed: usize,
    pub landings: usize,
    pub crates: usize,
    /// Hours a session had a job open ([`waited`]), not yet over the landings.
    pub waiting: Num,
    /// The green runs of each suite, and the lines on main that say why one costs more.
    pub runs: Vec<Run>,
    pub reasons: Vec<Reason>,
    /// How many test programs each crate of main has now ([`suite_cost::programs_of`]).
    pub programs: BTreeMap<String, (u64, u64)>,
    /// The tests that were red on main; None when no log says.
    pub main_reds: Option<usize>,
}

/// One window measured: the coverage, the three numbers and what stands beside them.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    pub coverage: Option<f64>,
    pub ran: usize,
    pub used_h: f64,
    /// What the seats' own jobs used of it, by program.
    pub seats: BTreeMap<String, f64>,
    pub others_h: f64,
    /// Of the jobs that say what their steps used: all they used, and their compiling.
    pub stepped_h: f64,
    pub compile_h: f64,
    pub landings: usize,
    pub per_crate: Option<f64>,
    pub main_reds: Option<usize>,
    pub numbers: BTreeMap<&'static str, Num>,
}

/// Whose job it was: the landing system's by its kind, or a seat's.
fn whose(j: &Job, f: &Facts) -> String {
    match f.checks.get(&j.id) {
        Some(what) => format!("landing: {what}"),
        None if j.session.is_some() => "seats' own runs".to_owned(),
        None if j.seat.is_some() => "seats' jobs with no session named (edit checks)".to_owned(),
        None => "jobs that name nobody".to_owned(),
    }
}

pub fn read(f: &Facts) -> Reading {
    let mut ours: Vec<&Job> = f.jobs.iter().filter(|j| j.ours).collect();
    ours.sort_by(|a, b| a.finished.total_cmp(&b.finished));
    let ran: Vec<&&Job> = ours.iter().filter(|j| j.ran).collect();
    let metered = ran.iter().filter(|j| j.cpu_h.is_some()).count();
    let coverage = (!ran.is_empty()).then(|| metered as f64 / ran.len() as f64);
    let used_h: f64 = ours.iter().filter_map(|j| j.cpu_h).sum();
    let (stepped_h, compile_h) = ours.iter().filter_map(|j| Some((j.cpu_h?, j.compile_h?))).fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1));
    let others_h: f64 = f.jobs.iter().filter(|j| !j.ours).filter_map(|j| j.cpu_h).sum();
    let blind = match coverage {
        None => Some("no job of this project ended in the window".to_owned()),
        Some(c) if c < MIN_COVERAGE => Some(format!("CPU was read for {:.0}% of the jobs that ran, under the least it may be, {:.0}%", c * 100.0, MIN_COVERAGE * 100.0)),
        Some(_) => None,
    };
    let floor = (metered < ran.len()).then(|| format!("{} of the {} jobs that ran left no CPU reading, so this is the least it can be", ran.len() - metered, ran.len()));
    let few = ((f.landings as f64) < MIN_LANDINGS).then(|| format!("{} landings, fewer than {}", f.landings, MIN_LANDINGS));
    let mut numbers = BTreeMap::new();

    let mut door = f.door.clone();
    let blind_door = door.coverage.filter(|c| *c < MIN_COVERAGE).map(|c| format!("CPU was read for {:.0}% of the landing system's checks, under the least it may be, {:.0}%", c * 100.0, MIN_COVERAGE * 100.0));
    let few_landed = ((f.landed as f64) < MIN_LANDINGS).then(|| format!("{} changes landed by it, fewer than {}", f.landed, MIN_LANDINGS));
    door.value = door.value.filter(|_| blind_door.is_none() && few_landed.is_none()).map(|h| h / f.landed as f64);
    let parts = std::mem::take(&mut door.parts);
    if door.value.is_some() {
        door.parts = kept(parts.into_iter().map(|(k, v)| (k, v / f.landed as f64)).collect());
    }
    door.unknown.extend(blind_door.into_iter().chain(few_landed));
    numbers.insert("door_per_landing", door);

    let (mut parts, mut seats): (BTreeMap<String, f64>, BTreeMap<String, f64>) = Default::default();
    for j in &ours {
        let Some(h) = j.cpu_h else { continue };
        *parts.entry(whose(j, f)).or_default() += h;
        if !f.checks.contains_key(&j.id) {
            *seats.entry(j.family.clone()).or_default() += h;
        }
    }
    let n = f.landings.max(1) as f64;
    let mut used = Num { unknown: blind.iter().chain(&few).chain(&floor).cloned().collect(), no_limit: Some("the landing system's number has it".to_owned()), ..Num::default() };
    if blind.is_none() && few.is_none() {
        used.value = Some(used_h / n);
        used.parts = kept(parts.into_iter().map(|(k, v)| (k, v / n)).collect());
    }
    numbers.insert("used_per_landing", used);

    let green: HashSet<u64> = ours.iter().filter(|j| j.state == "SUCCEEDED").filter_map(|j| j.key).collect();
    // The answers had so far: a second green or a second red of the same tree, command and input tells nothing new.
    let mut had: HashSet<(u64, bool)> = HashSet::new();
    let mut nothing: BTreeMap<String, f64> = BTreeMap::new();
    let (mut thrown, mut thrown_dark) = (0usize, 0usize);
    for j in &ours {
        thrown += usize::from(j.ran && !j.judged());
        thrown_dark += usize::from(j.ran && !j.judged() && j.cpu_h.is_none());
        let false_red = j.state == "FAILED" && j.key.is_some_and(|k| green.contains(&k));
        let answer = j.key.filter(|_| j.judged()).map(|k| (k, j.state == "SUCCEEDED"));
        let again = answer.is_some_and(|a| had.contains(&a));
        let class = if !j.judged() { Some(j.thrown()) } else if false_red { Some("false red") } else if again { Some("same answer again") } else { None };
        if let (Some(c), Some(h)) = (class, j.cpu_h) {
            *nothing.entry(format!("{c}: {}", whose(j, f))).or_default() += h;
        }
        had.extend(answer);
    }
    let mut waste = Num { unknown: blind.iter().cloned().collect(), ..Num::default() };
    if blind.is_none() && used_h > 0.0 {
        let share: BTreeMap<String, f64> = nothing.into_iter().map(|(k, v)| (k, 100.0 * v / used_h)).collect();
        waste.value = Some(share.values().fold(0.0, |a, b| a + b));
        waste.parts = kept(share);
    }
    waste.unknown.push("jobs whose asker had left before they ended: the record does not say".to_owned());
    if thrown_dark > 0 {
        let why = format!("{thrown_dark} of the {thrown} runs thrown away left no CPU reading (a run called off keeps its last one since the cure of 12-23, so this shrinks as older runs leave the day)");
        waste.no_limit = (((thrown - thrown_dark) as f64) < THROWN_READ_MIN * thrown as f64).then(|| why.clone());
        waste.unknown.push(why);
    }
    numbers.insert("bought_nothing", waste);

    let mut waiting = f.waiting.clone();
    if let Some(why) = few {
        waiting.unknown.push(why);
        (waiting.value, waiting.parts) = (None, BTreeMap::new());
    }
    waiting.value = waiting.value.map(|h| h / n);
    waiting.parts = kept(waiting.parts.into_iter().map(|(k, v)| (k, v / n)).collect());
    numbers.insert("waiting_per_landing", waiting);

    Reading { coverage, ran: ran.len(), used_h, seats: kept(seats), others_h, stepped_h, compile_h, landings: f.landings, per_crate: (f.crates > 0 && blind.is_none()).then(|| used_h / f.crates as f64), main_reds: f.main_reds, numbers }
}

/// The landing system's core-hours in the window by what they were for, each as its own box used it.
fn door(checks: &[Checked], from: f64, to: f64) -> Num {
    let (mut num, mut read, mut all) = (Num::default(), 0usize, 0usize);
    for c in checks.iter().filter(|c| c.at > from && c.at <= to) {
        all += 1;
        let Some(h) = c.cpu_h else { continue };
        read += 1;
        *num.parts.entry(c.what.to_owned()).or_default() += h;
    }
    if all > 0 {
        num.value = Some(num.parts.values().sum());
        num.coverage = Some(read as f64 / all as f64);
    } else {
        num.unknown.push("the landing system checked nothing in the window".to_owned());
    }
    if read < all {
        num.unknown.push(format!("{} of its {all} checks left no CPU reading, so this is the least it can be", all - read));
    }
    num
}

/// Hours with a job open from its asking to its answer (or the window's end), each hour once a session, by seat; and each
/// kind's minutes from asked to answered.
fn waited<'a>(jobs: impl Iterator<Item = &'a Job>, from: f64, to: f64) -> Num {
    let mut open: BTreeMap<(&str, &str), Vec<(f64, f64)>> = BTreeMap::new();
    let mut kinds: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    let (mut nameless, mut undated) = (0usize, 0usize);
    for j in jobs.filter(|j| j.ours) {
        let Some(asked) = j.asked else {
            undated += 1;
            continue;
        };
        let done = if j.finished > 0.0 { j.finished } else { to };
        if asked >= to || done <= from {
            continue;
        }
        match &j.session {
            Some(session) => open.entry((j.seat.as_deref().unwrap_or("no seat named"), session.as_str())).or_default().push((asked.max(from), done.min(to))),
            None => nameless += 1,
        }
        if j.finished > 0.0 && done <= to && j.judged() {
            kinds.entry(j.kind.as_deref().unwrap_or("no kind")).or_default().push((done - asked).max(0.0) / 60.0);
        }
    }
    let mut num = Num::default();
    for ((seat, _), mut spans) in open {
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut upto = from;
        for (start, end) in spans {
            if end > upto {
                *num.parts.entry(seat.to_owned()).or_default() += (end - start.max(upto)) / HOUR;
                upto = end;
            }
        }
    }
    num.value = (!num.parts.is_empty()).then(|| num.parts.values().sum());
    if num.value.is_none() {
        num.unknown.push("no job in the window names the session that asked it".to_owned());
    }
    if nameless + undated > 0 {
        num.unknown.push(format!("{nameless} jobs name no session and {undated} no asking time"));
    }
    num.by_kind = kinds.into_iter().map(|(kind, mut min)| {
        min.sort_by(f64::total_cmp);
        let n = min.len();
        let within = min.iter().filter(|m| **m <= 10.0).count() as f64 / n as f64;
        (kind.to_owned(), json!({"answers": n, "median_min": r3(min[n / 2]), "p90_min": r3(min[n * 9 / 10]), "within_10_min": r3(within)}))
    }).collect::<Map<_, _>>().into();
    num
}

/// One day a limit can be made of.
#[derive(Clone, Debug, Default)]
pub struct Dated {
    pub day: String,
    pub at: f64,
    pub coverage: f64,
    pub num: Num,
}

/// The limit that days make: their median, the mean of each part, the least of their coverage.
fn limit_of(days: &[&Dated], now: f64) -> Option<Value> {
    let value = median(days.iter().filter_map(|d| d.num.value).collect())?;
    let mut parts: BTreeMap<String, f64> = BTreeMap::new();
    for (k, v) in days.iter().flat_map(|d| &d.num.parts) {
        *parts.entry(k.clone()).or_default() += v / days.len() as f64;
    }
    let parts: Map<String, Value> = parts.into_iter().map(|(k, v)| (k, json!(r3(v)))).collect();
    Some(json!({"value": r3(value), "parts": parts, "coverage": days.iter().map(|d| d.coverage).fold(1.0, f64::min), "set_at": now,
        "days": days.iter().map(|d| d.day.clone()).collect::<Vec<_>>()}))
}

/// The limit after this pass. None yet: the median of the reader's own first days. Then only downward: once `days` own days since it was set were read at least as well as
/// the days it came from, to their median when that is better.
pub fn tightened(limit: Option<&Value>, own: &[Dated], days: usize, now: f64) -> Option<Value> {
    let known = |d: &&Dated| d.num.value.is_some() && d.num.no_limit.is_none();
    let Some(limit) = limit else {
        let from: Vec<&Dated> = own.iter().filter(known).collect();
        return if from.len() < FIRST_DAYS { None } else { limit_of(&from, now) };
    };
    let (value, coverage, set_at) = (limit["value"].as_f64()?, limit["coverage"].as_f64().unwrap_or(1.0), limit["set_at"].as_f64().unwrap_or(now));
    let since: Vec<&Dated> = own.iter().filter(known).filter(|d| d.at > set_at && d.coverage >= coverage).collect();
    let better = since.len().checked_sub(days).and_then(|from| limit_of(&since[from..], now)).filter(|new| new["value"].as_f64().is_some_and(|v| v < value));
    Some(better.unwrap_or_else(|| limit.clone()))
}

/// The part that rose most against the limit's own days: its name, what it was, what it is.
pub fn moved(num: &Num, limit_parts: &BTreeMap<String, f64>) -> Option<(String, f64, f64)> {
    num.parts.iter().map(|(k, v)| (k.clone(), limit_parts.get(k).copied().unwrap_or(0.0), *v)).filter(|(_, was, is)| is > was)
        .max_by(|a, b| (a.2 - a.1).total_cmp(&(b.2 - b.1)))
}

/// One number against its limit, after this reading: its slot in the snapshot and the pages it is owed.
fn judge(key: &'static str, num: &Num, old: &Value, limit: Option<Value>, beside: &str, d: &Dials, now: f64) -> (Value, Vec<Value>) {
    let (_, says, unit) = NUMBERS.iter().find(|(k, _, _)| *k == key).expect("a declared number");
    // A limit carries the unit it was made in, so a day of another unit never tightens it.
    let mut limit = limit;
    if let Some(obj) = limit.as_mut().and_then(Value::as_object_mut) {
        obj.insert("unit".into(), json!(unit));
    }
    let bar = limit.as_ref().and_then(|l| l["value"].as_f64());
    let (mut since, mut runs) = (old["over"]["since"].as_f64(), old["over"]["readings"].as_u64().unwrap_or(0));
    match (num.value, bar) {
        (Some(v), Some(bar)) if v > bar * SLACK => {
            since = since.or(Some(now));
            runs += 1;
        }
        // Not read this time: neither a breach nor its end.
        (None, Some(_)) => {}
        _ => (since, runs) = (None, 0),
    }
    let part = moved(num, &limit.as_ref().map(|l| parts_of(&l["parts"])).unwrap_or_default());
    let part_words = part.as_ref().map_or_else(|| "no single part rose".to_owned(), |(k, was, is)| format!("the part that moved most is {k}: {} to {} {unit}", short(*was), short(*is)));
    let mut pages = Vec::new();
    if let (Some(v), Some(bar), Some(began)) = (num.value, bar, since.filter(|_| runs >= HOLD_READINGS)) {
        let seat = d.seat_of(part.as_ref().map_or("", |(k, _, _)| k.as_str()));
        let from = limit.as_ref().map(|l| words(&l["days"])).unwrap_or_default();
        let text = format!("{says}: {} {unit}, past its limit {} (the median of {from}; paged past x{}). {part_words}. {beside}. Nothing is stopped by this. See it: fab score", short(v), short(bar), SLACK);
        pages.push(json!({"key": key, "seat": seat, "text": text}));
        if now - began >= THIRD_DAY_S {
            pages.push(json!({"key": format!("{key}:third-day"), "seat": seat, "text": format!("third day over its limit. {text}")}));
        }
    } else if let (None, Some(_)) = (num.value, since.filter(|_| runs >= HOLD_READINGS)) {
        // An unread hour does not clear a page that stands.
        pages = old["pages"].as_array().cloned().unwrap_or_default();
    }
    let mut slot = num.to_json();
    slot["says"] = json!(says);
    slot["unit"] = json!(unit);
    slot["limit"] = json!(limit);
    slot["over"] = json!({"since": since, "readings": runs});
    slot["moved"] = json!(part.map(|(k, was, is)| json!({"part": k, "was": r3(was), "is": r3(is)})));
    slot["status"] = json!(match (num.value, bar) {
        (None, _) => "unknown",
        (_, None) => "no limit yet",
        (Some(v), Some(bar)) if v > bar * SLACK => "over",
        _ => "within",
    });
    slot["pages"] = json!(pages);
    (slot, pages)
}

fn words(v: &Value) -> String {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
}

fn short(v: f64) -> String {
    if v.abs() >= 10.0 { format!("{v:.1}") } else { format!("{v:.2}") }
}

/// The unit a number is kept in, the one its days and its limit must carry to be read.
fn unit_of(key: &str) -> &'static str {
    NUMBERS.iter().find(|(k, _, _)| *k == key).map_or("", |(_, _, u)| *u)
}

/// Whether a saved value of `key` is in today's unit. Only the door's was ever another, so only its older values,
/// which name none, are kept for display and read for no limit.
fn in_unit(key: &str, saved: &Value) -> bool {
    saved["unit"].as_str().map_or(key != "door_per_landing", |unit| unit == unit_of(key))
}

fn day_name(at: f64) -> Option<String> {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_date())
}

fn dated(days: &Map<String, Value>, key: &str) -> Vec<Dated> {
    let mut out: Vec<Dated> = days.iter().filter(|(_, row)| in_unit(key, &row["numbers"][key])).map(|(day, row)| Dated {
        day: day.clone(),
        at: row["at"].as_f64().unwrap_or(0.0),
        coverage: row["numbers"][key]["coverage"].as_f64().or_else(|| row["coverage"].as_f64()).unwrap_or(0.0),
        num: Num::of_json(&row["numbers"][key]),
    }).collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.day.cmp(&b.day)));
    out
}

fn day_row(r: &Reading, at: f64) -> Value {
    let numbers: Map<String, Value> = r.numbers.iter().map(|(k, n)| {
        let mut v = n.to_json();
        let obj = v.as_object_mut().expect("an object");
        obj.remove("by_kind");
        obj.insert("unit".into(), json!(unit_of(k)));
        ((*k).to_owned(), v)
    }).collect();
    json!({"at": at, "coverage": r.coverage, "landings": r.landings, "numbers": numbers})
}

/// Apply the same observation boundary to cached costs as to a new pass.
/// Keep historical limits and accepted reasons, but never page on history.
pub(crate) fn retire_missing_suites(costs: &mut Value) {
    let at = costs["at"].as_f64();
    if let Some(suites) = costs.get_mut("suites") {
        suite_cost::retire_missing(suites, at);
    }
    if let Some(mut pages) = costs.get_mut("pages").and_then(Value::as_array_mut).map(std::mem::take) {
        // Program counts share the suite: prefix but are not CPU samples. Remove only a retired sample's page.
        pages.retain(|p| p["key"].as_str().and_then(|k| k.strip_prefix("suite:"))
            .is_none_or(|name| costs["suites"][name]["status"] != "not observed"));
        costs["pages"] = Value::Array(pages);
    }
}

/// One pass: the last 24 h read, the limits moved and each number judged. `old` is the snapshot's last `costs`. None: read
/// within the hour, so the last one stands.
pub fn pass(old: &Value, d: &Dials, now: f64, window: &mut dyn FnMut(f64, f64) -> Result<Facts, String>) -> Option<Value> {
    if old["at"].as_f64().is_some_and(|at| (0.0..FRESH_S).contains(&(now - at))) {
        return None;
    }
    // Another project's days are not this one's: its limits start over.
    let same = old["project"].as_str().is_none_or(|p| p == d.project);
    let mut own = if same { old["days"].as_object().cloned().unwrap_or_default() } else { Default::default() };
    let mut doc = json!({"at": now, "project": d.project});
    let (mut suites, mut programs, mut warnings) = (old["suites"].clone(), old["programs"].clone(), Vec::new());
    suite_cost::retire_missing(&mut suites, old["at"].as_f64());
    let reading = window(now - DAY, now).map(|f| {
        (suites, warnings) = suite_cost::pass(&suites, &f.runs, &f.reasons, now);
        let more;
        (programs, more) = suite_cost::programs(&old["programs"], &f.programs, &f.reasons, now);
        warnings.extend(more);
        read(&f)
    });
    let (reading, unread) = match reading {
        Ok(r) => (r, None),
        Err(why) => {
            suite_cost::retire_missing(&mut suites, None);
            let numbers = NUMBERS.iter().map(|(k, _, _)| (*k, Num { unknown: vec![why.clone()], ..Num::default() })).collect();
            (Reading { numbers, ..Reading::default() }, Some(why))
        }
    };
    if let Some(today) = day_name(now).filter(|day| unread.is_none() && !own.contains_key(day)) {
        own.insert(today, day_row(&reading, now));
        while own.len() > DAYS_KEPT {
            let Some(first) = own.keys().min().cloned() else { break };
            own.remove(&first);
        }
    }
    let reds = reading.main_reds.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
    let beside = format!("Beside it: {} landings, {reds} red tests on main, CPU read for {} of {} jobs that ran", reading.landings, percent(reading.coverage), reading.ran);
    let (mut numbers, mut pages) = (Map::new(), Vec::new());
    for (key, num) in &reading.numbers {
        let before = if same { old["numbers"][*key].clone() } else { Value::Null };
        // A limit of another unit is display only: the limit is made anew from its first good days.
        let held = Some(&before["limit"]).filter(|l| l.is_object() && in_unit(key, l));
        let limit = tightened(held, &dated(&own, key), TIGHTEN_DAYS, now);
        let (slot, owed) = judge(key, num, &before, limit, &beside, d, now);
        numbers.insert((*key).to_owned(), slot);
        pages.extend(owed);
    }
    pages.extend(warnings.into_iter().map(|mut w| {
        w["seat"] = json!(d.seat_of(w["key"].as_str().unwrap_or("")));
        w
    }));
    doc["suites"] = suites;
    doc["programs"] = programs;
    doc["compiling"] = json!({"used_h": r3(reading.stepped_h), "compile_h": r3(reading.compile_h)});
    doc["unread"] = json!(unread);
    doc["coverage"] = json!(reading.coverage.map(r3));
    doc["ran"] = json!(reading.ran);
    doc["used_h"] = json!(r3(reading.used_h));
    doc["seats_by_program"] = json!(reading.seats.iter().map(|(k, v)| (k.clone(), json!(r3(*v)))).collect::<Map<_, _>>());
    doc["others_h"] = json!(r3(reading.others_h));
    doc["per_crate"] = json!(reading.per_crate.map(r3));
    doc["counter"] = json!({"landings": reading.landings, "main_reds": reading.main_reds});
    doc["numbers"] = Value::Object(numbers);
    doc["pages"] = json!(pages);
    doc["days"] = Value::Object(own);
    Some(doc)
}

fn percent(share: Option<f64>) -> String {
    share.map_or_else(|| "UNKNOWN".to_owned(), |c| format!("{:.0}%", c * 100.0))
}

/// The three numbers as `fab score` prints them under the board.
pub fn lines(doc: &Value) -> Vec<String> {
    let Some(at) = doc["at"].as_f64() else { return Vec::new() };
    let when = fleetd_infra::time::UtcTimestamp::from_unix_parts(at as i64, 0).map_or_else(|| "?".to_owned(), |t| t.format_utc_seconds());
    let num = |v: &Value| v.as_f64().map_or_else(|| "UNKNOWN".to_owned(), short);
    let mut out = vec![String::new(), format!("  what a landed change costs: project {}, the 24 h to {when}; CPU read for {} of {} jobs that ran", doc["project"].as_str().unwrap_or("?"), percent(doc["coverage"].as_f64()), doc["ran"])];
    for (key, says, unit) in NUMBERS {
        let n = &doc["numbers"][key];
        let limit = match n["limit"]["value"].as_f64() {
            Some(l) => format!("limit {} (median of {}; CPU read for {} then)", short(l), words(&n["limit"]["days"]), percent(n["limit"]["coverage"].as_f64())),
            None => n["no_limit"].as_str().map_or_else(|| "no limit yet".to_owned(), |why| format!("no limit: {why}")),
        };
        out.push(format!("  {says}: {} {unit}, {limit}: {}", num(&n["value"]), n["status"].as_str().unwrap_or("unknown")));
        let mut parts: Vec<(String, f64)> = parts_of(&n["parts"]).into_iter().collect();
        parts.sort_by(|a, b| b.1.total_cmp(&a.1));
        if !parts.is_empty() {
            out.push(format!("      parts: {}", parts.iter().take(9).map(|(k, v)| format!("{k} {}", short(*v))).collect::<Vec<_>>().join(", ")));
        }
        if let Some(m) = n["moved"].as_object().filter(|_| n["status"] == "over") {
            out.push(format!("      moved most: {} {} to {}", m["part"].as_str().unwrap_or("?"), num(&m["was"]), num(&m["is"])));
        }
        let mut kinds: Vec<(&String, &Value)> = n["by_kind"].as_object().into_iter().flatten().collect();
        kinds.sort_by_key(|(_, k)| std::cmp::Reverse(k["answers"].as_u64()));
        if !kinds.is_empty() {
            out.push(format!("      asked to answered: {}", kinds.iter().take(6).map(|(kind, k)| format!("{kind} {} min (9 of 10 within {}; {} answers)", num(&k["median_min"]), num(&k["p90_min"]), k["answers"])).collect::<Vec<_>>().join(", ")));
        }
        for why in n["unknown"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            out.push(format!("      unknown: {why}"));
        }
    }
    out.push(format!("  counter: {} landings, {} red tests on main; per changed crate {} core-h", doc["counter"]["landings"], doc["counter"]["main_reds"].as_u64().map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string()), num(&doc["per_crate"])));
    let mut seats: Vec<(String, f64)> = parts_of(&doc["seats_by_program"]).into_iter().collect();
    seats.sort_by(|a, b| b.1.total_cmp(&a.1));
    if !seats.is_empty() {
        out.push(format!("  the seats' own jobs of it, in core-h: {}", seats.iter().take(6).map(|(k, v)| format!("{k} {}", short(*v))).collect::<Vec<_>>().join(", ")));
    }
    out.push(format!("  compiling: {} of the {} core-h of the jobs that say what their steps used", num(&doc["compiling"]["compile_h"]), num(&doc["compiling"]["used_h"])));
    out.extend(suite_cost::lines(&doc["suites"], at));
    out.extend(suite_cost::program_line(&doc["programs"]));
    out.push(format!("  other projects used {} core-h in the same time (no limit)", num(&doc["others_h"])));
    out
}

/// The live records behind [`pass`]: fabd's jobs, the log of the landing, and main's landings.
pub struct Live<'a> {
    pub sources: &'a Sources,
    pub global_dir: &'a Path,
}

const WORK_COST_LOG_CACHE_CAP: usize = 8;

#[derive(Default)]
struct CachedWorkCostLog {
    tail: fleetd_land::log::Tail,
    checked: Vec<Checked>,
    landed: Vec<f64>,
}

#[derive(Default)]
struct WorkCostLogCache {
    clock: u64,
    entries: HashMap<PathBuf, (u64, CachedWorkCostLog)>,
}

impl WorkCostLogCache {
    fn insert(&mut self, path: PathBuf, value: CachedWorkCostLog) {
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(path, (self.clock, value));
        while self.entries.len() > WORK_COST_LOG_CACHE_CAP {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

fn work_cost_log_cache() -> &'static std::sync::Arc<std::sync::Mutex<WorkCostLogCache>> {
    static CACHE: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<WorkCostLogCache>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(WorkCostLogCache::default()))
    })
}

fn checked_from_log(log: &Path) -> Result<(Vec<Checked>, Vec<f64>), String> {
    if log.extension().is_some_and(|x| x == "zst") {
        let rows = fleetd_land::log::read(log).map_err(|e| e.0)?;
        let (mut out, mut landed) = (Vec::new(), Vec::new());
        for row in &rows {
            checked_push(row, &mut out, &mut landed);
        }
        return Ok((out, landed));
    }
    let key = log.to_path_buf();
    let mut cached = work_cost_log_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries
        .remove(&key)
        .map(|(_, v)| v)
        .unwrap_or_default();
    let (mut delta_checked, mut delta_landed) = (Vec::new(), Vec::new());
    let (anew, _) = cached
        .tail
        .fold(log, |row| checked_push(&row, &mut delta_checked, &mut delta_landed))
        .map_err(|e| e.0)?;
    if let Some(said) = cached.tail.strange() {
        return Err(format!("{}: {said}", log.display()));
    }
    if anew {
        cached.checked = delta_checked;
        cached.landed = delta_landed;
    } else {
        cached.checked.extend(delta_checked);
        cached.landed.extend(delta_landed);
    }
    let result = (cached.checked.clone(), cached.landed.clone());
    work_cost_log_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, cached);
    Ok(result)
}

impl Live<'_> {
    pub fn facts(&self, d: &Dials, from: f64, to: f64, now: f64) -> Result<Facts, String> {
        let (name, repo) = registry_entry(self.global_dir, &d.project)?;
        let (landings, crates) = landings(&repo, from, to)?;
        let log = fleetd_land::lands::log_of(&self.sources.logs, &git(&repo, &["remote", "get-url", "origin"])?).ok_or_else(|| format!("no landing system stands for {name}"))?;
        let (all, landed_at) = checked_from_log(&log)?;
        let (jobs, still) = jobs(&self.sources.fabd_state.join("fabd.sqlite3"), self.sources.record_key, &name, &d.suites, from, to, now)?;
        // A commit's line is looked for over three days: its suite's median moves only once most runs hold it.
        let reasons = suite_cost::reasons(&git(&repo, &["log", &format!("--since=@{} +0000", (to - 3.0 * DAY) as i64), &format!("--until=@{} +0000", to as i64), "--grep=^Test-Cost:", "--format=%x01%H%n%B", "origin/main"])?);
        let runs: Vec<Run> = jobs.iter().filter(|j| j.state == "SUCCEEDED").filter_map(|j| Some(Run { suite: j.suite.clone()?, node: j.node.clone(), at: j.finished, cpu_s: j.cpu_h? * HOUR })).collect();
        let mut programs = BTreeMap::new();
        if d.suites.contains_key(&d.project) {
            // Every manifest has a [package] line, so a grep that finds nothing is a failed read and never a count of 0.
            let manifests = git(&repo, &["grep", "-E", suite_cost::MANIFEST_LINES, "origin/main", "--", ":(glob)rust/crates/*/Cargo.toml"])?;
            programs = suite_cost::programs_of(&manifests, &git(&repo, &["ls-tree", "-r", suite_cost::TREE_FORMAT, "origin/main", "rust/crates/"])?);
        }
        let within = |at: f64| at > from && at <= to;
        let reds: HashSet<&str> = all.iter().filter(|c| within(c.at)).filter_map(|c| c.red.as_deref()).collect();
        Ok(Facts {
            waiting: waited(jobs.iter().chain(&still), from, to),
            door: door(&all, from, to),
            landed: landed_at.into_iter().filter(|at| within(*at)).count(),
            main_reds: Some(reds.len()),
            checks: all.iter().map(|c| (c.job.clone(), c.what)).collect(),
            runs,
            reasons,
            programs,
            jobs,
            landings,
            crates,
        })
    }
}

/// The changes landed in the window (each a merge on main's first-parent line) and the crates each touched, summed.
fn landings(repo: &str, from: f64, to: f64) -> Result<(usize, usize), String> {
    let (since, until) = (format!("--since=@{} +0000", from as i64), format!("--until=@{} +0000", to as i64));
    let out = git(repo, &["log", "--first-parent", "--merges", "-m", "--name-only", &since, &until, "--format=%x01", "origin/main"])?;
    let blocks: Vec<&str> = out.split('\u{1}').skip(1).collect();
    let crates = blocks.iter().map(|b| b.lines().filter_map(|f| f.strip_prefix("rust/crates/")?.split('/').next()).collect::<HashSet<_>>().len()).sum();
    Ok((blocks.len(), crates))
}

fn repo_ids(db: &Connection, why: &dyn Fn(rusqlite::Error) -> String, name: &str) -> Result<HashSet<String>, String> {
    let mut q = db.prepare("SELECT project_id FROM repos WHERE display_name = ?1").map_err(&why)?;
    let mut ours: HashSet<String> = HashSet::new();
    for id in q.query_map([name], |r| r.get::<_, String>(0)).map_err(&why)? {
        ours.insert(id.map_err(&why)?);
    }
    // The project's own row names it by its current word; record_extras holds what it was called before (server.rs
    // op_project_rename writes FORMER_KEY there). Read it by the id the current name resolves to, so the old name is
    // followed even when the repos row was never moved to the new one.
    let mut p = db.prepare("SELECT project_id FROM projects WHERE display_name = ?1").map_err(&why)?;
    let ids: Vec<String> = p.query_map([name], |r| r.get::<_, String>(0)).map_err(&why)?.collect::<Result<_, _>>().map_err(&why)?;
    for id in &ids {
        let mut e = db.prepare("SELECT doc FROM record_extras WHERE kind = 'project' AND id = ?1").map_err(&why)?;
        let doc: Option<String> = e.query_row([id], |r| r.get::<_, String>(0)).optional().map_err(&why)?;
        let Some(text) = doc else { continue };
        let parsed: Result<Value, serde_json::Error> = serde_json::from_str(&text);
        let Value::Object(doc) = parsed.map_err(|e| format!("fabd's record did not read: {e}"))? else { continue };
        for old in doc.get("former_names").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if old.is_empty() || old == name { continue; }
            for id in q.query_map([old], |r| r.get::<_, String>(0)).map_err(&why)? {
                ours.insert(id.map_err(&why)?);
            }
        }
    }
    Ok(ours)
}

/// Every job that ended in the window, and with them those of this project asked before its end and still open then. The ids
/// come from fabd's small finished_jobs table; each spec is then its own short read, so no snapshot is held over the whole pass and fabd's checkpoints are never kept waiting.
fn jobs(db: &Path, record_key: &str, project: &str, suites: &Map<String, Value>, from: f64, to: f64, now: f64) -> Result<(Vec<Job>, Vec<Job>), String> {
    let why = |e: rusqlite::Error| format!("fabd's record did not read: {e}");
    let db = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(why)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(why)?;
    let ours: HashSet<String> = repo_ids(&db, &why, project)?;
    if ours.is_empty() {
        return Err(format!("fabd knows no repo named {project}"));
    }
    // Each project's suites by id: the name a run is kept under, and the words of its command that say it is one.
    let mut named: HashMap<String, Vec<(String, &str)>> = HashMap::new();
    for (project, of) in suites {
        let ids: Vec<String> = repo_ids(&db, &why, project)?.into_iter().collect();
        let words: Vec<(String, &str)> = of.as_object().into_iter().flatten().filter_map(|(suite, words)| Some((format!("{project}/{suite}"), words.as_str().filter(|w| !w.is_empty())?))).collect();
        named.extend(ids.into_iter().map(|id| (id, words.clone())));
    }
    let mut q = db.prepare("SELECT project_id, job_id, state, exit_code, reason, finished_at FROM finished_jobs WHERE finished_at > ?1 AND finished_at <= ?2").map_err(why)?;
    let until = if to < now { to + LATE_ANSWER_S } else { to };
    let mut found: Vec<(String, Job)> = q.query_map([from as i64, until as i64], |r| {
        let project: String = r.get(0)?;
        let job = Job { ours: ours.contains(&project), id: r.get(1)?, state: r.get(2)?, exit: r.get(3)?, reason: r.get::<_, Option<String>>(4)?.unwrap_or_default(), finished: r.get::<_, i64>(5)? as f64, ..Job::default() };
        Ok((project, job))
    }).map_err(why)?.collect::<Result<_, _>>().map_err(why)?;
    let mut q = db.prepare("SELECT project_id, job_id, state FROM jobs WHERE state IN ('ACCEPTED', 'DISPATCHED', 'RUNNING', 'CANCEL_REQUESTED')").map_err(why)?;
    for row in q.query_map([], |r| Ok((r.get(0)?, Job { id: r.get(1)?, state: r.get(2)?, ..Job::default() }))).map_err(why)? {
        let (project, mut job): (String, Job) = row.map_err(why)?;
        job.ours = ours.contains(&project);
        found.push((project, job));
    }
    found.retain(|(_, j)| j.ours || (j.finished > 0.0 && j.finished <= to));
    let mut q = db.prepare("SELECT spec FROM job_specs WHERE project_id = ?1 AND job_id = ?2").map_err(why)?;
    let (mut out, mut still, mut torn) = (Vec::with_capacity(found.len()), Vec::new(), 0usize);
    for (project, mut job) in found {
        let spec: Option<Spec> = q.query_row([&project, &job.id], |r| Ok(r.get_ref(0)?.as_bytes().ok().and_then(|b| spec_of(b, record_key)))).map_err(why)?;
        let Some(spec) = spec else {
            torn += 1;
            continue;
        };
        let rec = spec.record;
        job.ran = rec.assigned_host.is_some();
        job.node = rec.assigned_host.unwrap_or_default();
        job.suite = named.get(&project).and_then(|of| {
            let words = spec.argv.as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
            of.iter().find(|(_, w)| words.contains(w)).map(|(suite, _)| suite.clone())
        });
        let steps = rec.kind_use.map(|u| u.steps).unwrap_or_default();
        job.compile_h = (!steps.is_empty()).then(|| steps.iter().filter(|s| s.kind.as_deref() == Some("compile")).filter_map(|s| s.used_core_s).sum::<f64>() / HOUR);
        job.cpu_h = rec.cpu_s.filter(|s| s.is_finite() && *s >= 0.0).map(|s| s / HOUR);
        job.asked = rec.created_ms.map(|ms| ms / 1000.0);
        (job.seat, job.session) = rec.serves.map_or((None, None), |s| (s.seat, s.session));
        job.kind = rec.work_kind.and_then(|k| k.kind);
        job.family = rec.family.unwrap_or_else(|| "no program named".to_owned());
        job.key = spec.tree.map(|tree| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (&project, tree, spec.argv.to_string(), spec.input.to_string()).hash(&mut h);
            h.finish()
        });
        if job.finished > 0.0 && job.finished <= to { out.push(job) } else { still.push(job) }
    }
    if torn > 0 {
        return Err(format!("{torn} job records did not decode"));
    }
    Ok((out, still))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_800_000_000.0;

    fn dials() -> Dials {
        Dials { part_seats: json!({"train:": "gate-owner"}).as_object().cloned().unwrap(), ..Dials::of(&|_| None) }
    }

    /// A day of 30 landings, each with 2 core-h of type check and 3 of tests, and what is planted in it.
    fn day(from: f64, landings: usize, planted_h: f64, dark: usize) -> Facts {
        let mut parts: BTreeMap<&'static str, f64> = BTreeMap::from([(TYPES, 2.0), (TESTS, 3.0)]);
        if planted_h > 0.0 {
            parts.insert("train: one-more-check", planted_h);
        }
        let whole: f64 = parts.values().sum();
        let job = |i: usize, cpu_h| Job { id: format!("job_{i}"), ours: true, ran: true, cpu_h, state: "SUCCEEDED".into(), exit: Some(0), finished: from + i as f64, key: Some(i as u64), family: "cargo test".into(), ..Job::default() };
        let mut jobs: Vec<Job> = (0..30).map(|i| job(i, Some(whole))).collect();
        jobs.extend((30..30 + dark).map(|i| job(i, None)));
        let checks: Vec<Checked> = (0..30).flat_map(|i| parts.iter().map(move |(what, h)| Checked { at: from + 1.0, job: format!("job_{i}"), what, cpu_h: Some(*h), ..Checked::default() })).collect();
        let door = door(&checks, from, from + DAY);
        Facts { jobs, checks: checks.iter().map(|c| (c.job.clone(), TESTS)).collect(), door, landed: landings, landings, crates: 40, main_reds: Some(1), ..Facts::default() }
    }

    /// The numbers and pages after passes an hour apart over three quiet days on record: three quiet, then `hours` of `now_facts`.
    fn after(d: &Dials, hours: usize, now_facts: &dyn Fn(f64) -> Facts) -> Value {
        let quiet = |ago: f64| (day_name(NOW - ago * DAY).unwrap(), day_row(&read(&day(NOW, 30, 0.0, 0)), NOW - ago * DAY));
        let mut doc = json!({"project": d.project, "days": Value::Object((1..=3).map(|n| quiet(n as f64)).collect())});
        for i in 0..hours + 3 {
            let now = NOW + i as f64 * HOUR;
            let mut read = |from: f64, to: f64| Ok(if to < now || i < 3 { day(from, 30, 0.0, 0) } else { now_facts(from) });
            doc = pass(&doc, d, now, &mut read).expect("an hour later is read");
        }
        doc
    }

    #[test]
    fn missing_suite_keeps_its_limit_but_not_its_warning() {
        let row = json!({"at": NOW - DAY, "unit": suite_cost::UNIT, "lowest_s": 431, "set_at": NOW - DAY, "raised": {"sha":"abc"}, "spent":["abc"],
            "last_s":561, "times":1.30, "runs":60, "status":"dearer", "readings":16});
        let mut old = json!({"at": NOW, "suites":{"staging":row, "fleet/live":row}, "pages":[{"key":"suite:staging"},{"key":"suite:fleet/live"}]});
        old["suites"]["fleet/live"]["at"] = json!(NOW);
        let board = |costs: &Value| crate::score::score_lines(&json!({"metrics":{}, "costs":costs}), NOW).join("\n");
        let text = board(&old);
        assert!(!text.contains("staging: 561 s") && text.contains("fleet/live: 561 s"), "{text}");
        let mut cached = old.clone();
        retire_missing_suites(&mut cached);
        assert_eq!(cached["pages"], json!([{"key":"suite:fleet/live"}]));
        assert_eq!(cached["suites"]["staging"]["status"], "not observed");
        assert!(cached["suites"]["staging"]["last_s"].is_null());
        let sample = |before: &Value, at, suite: &str| pass(before, &dials(), at, &mut |from, _| {
            let mut f = day(from, 30, 0.0, 0);
            f.runs = vec![Run { suite: suite.into(), node: "unit".into(), at, cpu_s: 561.0 }; 10];
            Ok(f)
        }).unwrap();
        let next = sample(&old, NOW + HOUR, "fleet/live");
        let absent = &next["suites"]["staging"];
        assert!(absent["last_s"].is_null() && absent["times"].is_null());
        assert_eq!(absent["readings"], 0);
        for key in ["lowest_s", "set_at", "raised", "spent", "at"] {
            assert_eq!(absent[key], row[key]);
        }
        assert_eq!(next["pages"][0]["key"], "suite:fleet/live");
        let unread = pass(&next, &dials(), NOW + 2.0 * HOUR, &mut |_, _| Err("not read".into())).unwrap();
        assert_eq!(unread["suites"]["fleet/live"]["readings"], 0);
        for before in [&old, &unread] {
            let back = sample(before, NOW + 3.0 * HOUR, "staging");
            assert_eq!(back["suites"]["staging"]["readings"], 1);
            assert_eq!(back["pages"], json!([]));
        }
    }

    /// What this is for: one more check on every change is paged with that check named and its owner woken, after two
    /// readings and not one, again on the third day.
    #[test]
    fn a_planted_cost_pages_once_it_holds_with_its_part_named() {
        let d = dials();
        let dearer = |from| day(from, 30, 4.0, 0);
        let first = after(&d, 1, &dearer);
        assert_eq!(first["numbers"]["door_per_landing"]["limit"]["value"], 5.0, "{first:#}");
        assert_eq!(first["numbers"]["door_per_landing"]["value"], 9.0);
        assert_eq!(first["pages"], json!([]), "one reading over is not yet a page");

        let second = after(&d, 2, &dearer);
        let pages = second["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 1, "{pages:#?}");
        assert_eq!((pages[0]["key"].as_str(), pages[0]["seat"].as_str()), (Some("door_per_landing"), Some("gate-owner")));
        let text = pages[0]["text"].as_str().unwrap();
        for want in ["9.00 core-h", "limit 5.00", "train: one-more-check: 0.00 to 4.00", "30 landings", "1 red tests on main"] {
            assert!(text.contains(want), "{want:?} in {text}");
        }
        let third_day = after(&d, 50, &dearer);
        let keys: Vec<&str> = third_day["pages"].as_array().unwrap().iter().filter_map(|p| p["key"].as_str()).collect();
        assert_eq!(keys, ["door_per_landing", "door_per_landing:third-day"]);
        assert_eq!(third_day["numbers"]["door_per_landing"]["limit"]["value"], 5.0, "two dearer days loosen nothing");

        let all = Dials { part_seats: json!({"": "anyone", "train:": "gate-owner"}).as_object().cloned().unwrap(), ..d.clone() };
        assert_eq!((all.seat_of("suite:clippy"), all.seat_of("train: tests"), d.seat_of("suite:clippy")), (Some("anyone"), Some("gate-owner"), None));

    }

    /// UNKNOWN is said, never 0: under 20 landings, under the least coverage, with no session named.
    #[test]
    fn what_the_record_cannot_say_is_unknown() {
        let few = read(&day(NOW, 19, 0.0, 0));
        assert_eq!((few.numbers["used_per_landing"].value, few.numbers["door_per_landing"].value), (None, None));
        assert!(few.numbers["used_per_landing"].unknown[0].starts_with("19 landings"), "{few:?}");
        assert_eq!(read(&day(NOW, 20, 0.0, 0)).numbers["used_per_landing"].value, Some(7.5));
        let dark = read(&day(NOW, 30, 0.0, 31));
        assert_eq!((dark.numbers["used_per_landing"].value, dark.per_crate), (None, None), "{dark:?}");
        assert_eq!(dark.numbers["waiting_per_landing"].value, None);

        let mut f = day(NOW, 30, 0.0, 0);
        (f.jobs[0].state, f.jobs[0].exit) = ("FAILED".into(), Some(1));
        assert_eq!(read(&f).numbers["bought_nothing"].value, Some(0.0), "a true red bought its answer");
        f.jobs[3].key = f.jobs[0].key;
        f.jobs[2].key = f.jobs[1].key;
        let told = &read(&f).numbers["bought_nothing"];
        let share = |why: &str| told.parts[&format!("{why}: landing: {TESTS}")];
        assert!((share("false red") - 100.0 / 30.0).abs() < 1e-9 && (share("same answer again") - 100.0 / 30.0).abs() < 1e-9, "{told:?}");
    }

    /// The share that bought nothing is then the least it can be, shown with why, and its days make no limit.
    #[test]
    fn waste_whose_cost_was_not_read_makes_no_limit() {
        let mut f = day(NOW, 30, 0.0, 0);
        for j in &mut f.jobs[..3] {
            (j.state, j.exit, j.reason) = ("CANCELLED".into(), Some(-1), "superseded by job_x (same branch and question, newer push)".into());
        }
        let known = read(&f).numbers["bought_nothing"].clone();
        assert_eq!((known.value, known.parts["thrown away: a newer push: landing: the tests behind it"], &known.no_limit), (Some(10.0), 10.0, &None));
        f.jobs[0].cpu_h = None;
        let dark = read(&f).numbers["bought_nothing"].clone();
        assert!(dark.value.is_some() && dark.no_limit.as_deref().is_some_and(|w| w.starts_with("1 of the 3 runs thrown away")), "{dark:?}");
        let days = |n: &Num| -> Vec<Dated> { (0..3).map(|i| Dated { day: format!("day-{i}"), at: NOW + i as f64, coverage: 1.0, num: Num::of_json(&n.to_json()) }).collect() };
        assert!(tightened(None, &days(&known), 3, NOW).is_some());
        assert_eq!(tightened(None, &days(&dark), 3, NOW), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn work_cost_checked_from_log_scans_incrementally_across_calls() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-workcost-log-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");

        let landed_entry = |seq: u64, at_ms: u64, lane: &str, commit: &str, parent: &str| {
            use fleetd_land::kinds::{ChangeId, Landed, Oid, Place, Touched};
            let entry = Entry::new(
                seq,
                at_ms,
                Event::Landed(Landed {
                    touched: Touched { parts: ["rust".into()].into_iter().collect(), ..Default::default() },
                    ..Landed::plain(ChangeId(lane.into()), "seat-a".into(), Place {
                        commit: Oid::try_from(commit.to_owned()).unwrap(),
                        tree: Oid::try_from("2222222222222222222222222222222222222222".to_owned()).unwrap(),
                        parent: Oid::try_from(parent.to_owned()).unwrap(),
                    }, at_ms - 1000)
                }),
            );
            serde_json::to_string(&entry).unwrap()
        };

        let pad = "p".repeat(1400);
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            for seq in 1..=2000u64 {
                writeln!(
                    f,
                    "{}",
                    serde_json::to_string(&Entry::new(
                        seq,
                        1_798_000_000_000u64 + seq * 1000,
                        Event::Beat { tally: None, part: "behind".into(), round: seq, did: pad.clone(), ended: None },
                    ))
                    .unwrap()
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                landed_entry(
                    2001,
                    1_798_003_000_000,
                    "lane/a",
                    "1111111111111111111111111111111111111111",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                )
            )
            .unwrap();
        }
        let len = std::fs::metadata(&log_path).unwrap().len();
        assert!(len > 2_800_000, "fixture too small: {len}");

        let (_, landed0) = checked_from_log(&log_path).expect("cold read");
        assert_eq!(landed0.len(), 1);

        for step in 1..=3u64 {
            {
                let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
                writeln!(
                    f,
                    "{}",
                    landed_entry(
                        2001 + step,
                        1_798_003_000_000 + step * 1000,
                        &format!("lane/b-{step}"),
                        &format!("{:040x}", step + 10),
                        "1111111111111111111111111111111111111111"
                    )
                )
                .unwrap();
            }
            let (_, landed) = checked_from_log(&log_path).expect("warm read");
            assert_eq!(landed.len(), (1 + step) as usize);
        }

        let full = checked(&fleetd_land::log::read(&log_path).expect("full read"));
        let inc = checked_from_log(&log_path).expect("unchanged read");
        assert_eq!(inc, full, "incremental cache must match full log::read");

        // Truncation/rewrite must reset the cached state cleanly.
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            writeln!(
                f,
                "{}",
                landed_entry(
                    1,
                    1_798_009_000_000,
                    "lane/reset",
                    "3333333333333333333333333333333333333333",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                )
            )
            .unwrap();
        }
        let (_, reset_landed) = checked_from_log(&log_path).expect("reset read");
        assert_eq!(reset_landed.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_renamed_project_is_found_once_under_its_new_name() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE projects (project_id TEXT PRIMARY KEY, team_id TEXT, display_name TEXT);
             CREATE TABLE repos (project_id TEXT, repo_id TEXT, display_name TEXT);
             CREATE TABLE record_extras (kind TEXT, id TEXT, doc TEXT);
             INSERT INTO projects VALUES ('prj_1', 'team', 'new');
             INSERT INTO repos VALUES ('prj_1', 'rep_1', 'old');
             INSERT INTO record_extras VALUES ('project', 'prj_1', '{\"former_names\":[\"old\"]}');"
        ).unwrap();
        let why = |e: rusqlite::Error| format!("fabd's record did not read: {e}");
        let ours = repo_ids(&db, &why, "new").expect("the new name resolves through the old one");
        assert_eq!(ours.iter().collect::<Vec<_>>(), vec!["prj_1"], "found once, under the new name");
        // The old name alone also resolves (the repos row still holds it), and so does an unknown name.
        assert_eq!(repo_ids(&db, &why, "old").expect("old resolves"), HashSet::from(["prj_1".to_string()]));
        assert!(repo_ids(&db, &why, "no-such-project").unwrap().is_empty(), "an unknown name finds nothing");
        // A project with no former_names row is found by its current name alone, never as "no former name" said.
        db.execute_batch("INSERT INTO projects VALUES ('prj_2', 'team', 'plain'); INSERT INTO repos VALUES ('prj_2', 'rep_2', 'plain');").unwrap();
        assert_eq!(repo_ids(&db, &why, "plain").expect("plain resolves"), HashSet::from(["prj_2".to_string()]));
    }
}

#[test]
fn brief17137_plain_cpu_and_no_old_unit_limit() {
    let now = 1_800_000_000.0;
    let checks = [Checked { at: now - 1.0, job: "j1".into(), what: TYPES, node: "box-a".into(), cpu_h: Some(1.0), ..Checked::default() },
        Checked { at: now - 1.0, job: "j2".into(), what: TYPES, node: "box-b".into(), cpu_h: Some(3.0), ..Checked::default() }];
    assert_eq!(door(&checks, now - DAY, now).value, Some(4.0), "the door counts the CPU each box used");
    let d = Dials::of(&|_| None);
    // A day as the snapshot held it before the unit: no unit on the number, and a limit made of those days.
    let day = |n: usize, unit: Option<&str>| json!({"at": now - (n + 1) as f64 * DAY,
        "numbers": {"door_per_landing": {"value": 3.0, "coverage": 1.0, "unit": unit}}});
    let days = |unit: Option<&str>| Value::Object((0..3).map(|n| (format!("day-{n}"), day(n, unit))).collect());
    let read = |old: &Value| pass(old, &d, now, &mut |_, _| Ok(Facts { jobs: vec![], door: Num::default(), ..Facts::default() })).unwrap();
    let old = json!({"project": d.project, "at": now - 2.0 * HOUR, "numbers": {"door_per_landing": {"limit": {"value": 2.875, "set_at": now - 4.0 * DAY, "coverage": 1.0}}}, "days": days(None)});
    assert!(read(&old)["numbers"]["door_per_landing"]["limit"].is_null(), "a day of no unit sets no limit");
    let fresh = json!({"project": d.project, "at": now - 2.0 * HOUR, "days": days(Some("core-h"))});
    let limit = &read(&fresh)["numbers"]["door_per_landing"]["limit"];
    assert_eq!(limit["value"], json!(3.0), "its first good days make the limit anew: {limit:#}");
    assert_eq!(limit["unit"], json!("core-h"));
    let waits = json!({"project": d.project, "at": now - 2.0 * HOUR, "numbers": {"waiting_per_landing": {"limit": {"value": 0.424, "set_at": now - HOUR, "coverage": 1.0}}}});
    assert_eq!(read(&waits)["numbers"]["waiting_per_landing"]["limit"]["value"], json!(0.424), "a number whose unit never changed keeps its limit");
}

#[test]
fn brief17137_same_jobs_do_not_confirm_a_rise() {
    let start = 1_800_000_000.0;
    let old = json!({"toy/check": {"unit": suite_cost::UNIT, "lowest_s":100, "set_at": start, "at": start, "readings":0}});
    let mut runs: Vec<_> = (0..10).map(|i| Run { suite:"toy/check".into(), node:"unit".into(), at:start + f64::from(i), cpu_s:130.0 }).collect();
    let read = |doc: &Value, rs: &[Run], hours: f64| suite_cost::pass(doc, rs, &[], start + hours * HOUR);
    let (first, p1) = read(&old, &runs, 1.0);
    assert!(p1.is_empty());
    assert_eq!(first["toy/check"]["readings"], 1);
    let (again, p2) = read(&first, &runs, 2.0);
    assert!(p2.is_empty(), "the same ten jobs confirmed themselves: {again}");
    runs.push(Run { at:start + 2.5 * HOUR, ..runs[0].clone() });
    let (confirmed, p3) = read(&again, &runs, 3.0);
    assert_eq!(p3.len(), 1);
    assert_eq!(p3[0]["key"], "suite:toy/check");
    let (_, p4) = read(&confirmed, &runs, 4.0);
    assert_eq!(p4, p3, "keep the outstanding page so the alarm does not clear and post twice");
}
