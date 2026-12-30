//! The test time keeper, half of `fleetd tick testsize`: what each project's repeated test commands cost on Fab, read
//! from fabd's job records, against that project's own best recent week. One open row at a time per project, in that
//! project, for its lead. It opens rows and does nothing else.
//!
//! Two things are compared. The core time of test jobs per landed change (a first-parent commit of the project's main), so a
//! project that works more is not told its tests got dearer; and the core time and wall time of one and the same repeated
//! command. A command run once a day is no repeated command; a browser walk, a timed or load trial, a mutation run, a
//! rehearsal or a bench is no test suite.

use fleetd_gates::land::ports::Filing;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;

/// A day begins at midnight in America/Los_Angeles, summer time aside.
const DAY_AT_S: i64 = 8 * 3600;
const DAY_S: i64 = 86_400;
/// Days kept, and read once each.
const KEPT_DAYS: i64 = 28;
/// The days that are "now": whole ones only.
const NOW_DAYS: i64 = 3;
/// Fixed test-cost growth multiplier (1.5x best recent week) before opening a lead row.
const GROWTH: f64 = 1.5;
/// A day whose test jobs often carry no core time says too little.
const UNREAD_MOST: f64 = 0.25;
/// Runs a command needs in a window before its mean says anything.
const RUNS_LEAST: u64 = 5;
/// Landed changes a week needs to stand as a best week, and the days that are now need to say anything.
const WEEK_LANDS_LEAST: u64 = 35;
const NOW_LANDS_LEAST: u64 = 10;
/// Less growth than this is no row: core-hours a day, and seconds of wall for one command.
const CORE_H_LEAST: f64 = 5.0;
const COMMAND_CORE_H_LEAST: f64 = 2.0;
const WALL_S_LEAST: f64 = 60.0;
/// A command that had its row is not named again for this long.
const AGAIN_S: i64 = 14 * DAY_S;
/// The next row of a project waits this long after the last one.
const NEXT_S: i64 = DAY_S;

const RUNNERS: [&str; 12] = ["land-tests", "land-checks", "land-gate", "test-gate", "cargo test", "cargo nextest", "pytest", "unittest", "vitest", "go test", "pnpm test", "npm test"];
const NOT_SUITES: [&str; 6] = ["mutant", "mutation", "rehears", "trial", "/bed/", "bench"];

#[derive(Default, Serialize, Deserialize)]
struct Book {
    /// By fabd's project id.
    #[serde(default)]
    ids: BTreeMap<String, Named>,
    /// By the registered project's name; fabd may know one project under several ids.
    #[serde(default)]
    projects: BTreeMap<String, Project>,
}

#[derive(Default, Serialize, Deserialize)]
struct Named {
    /// The registered project whose checkout holds its jobs' commits; empty: none found at `asked`.
    name: String,
    asked: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct Project {
    #[serde(default)]
    days: BTreeMap<i64, Day>,
    /// The last row: its id and when.
    #[serde(default)]
    row: Option<(String, i64)>,
    /// Commands that had a row, and when.
    #[serde(default)]
    named: BTreeMap<String, i64>,
    /// The first words of each command still kept.
    #[serde(default)]
    words: BTreeMap<String, String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Day {
    /// Every test job of the day, those with no core time, and the core seconds of the rest.
    jobs: u64,
    unread: u64,
    core_s: f64,
    /// The commands run twice or more that day.
    commands: BTreeMap<String, Runs>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Runs {
    /// All runs, and the core seconds of those whose time was read.
    n: u64,
    core_s: f64,
    /// Passed runs with a core time, their core seconds; passed runs with a wall time, their wall seconds.
    ok: u64,
    ok_core_s: f64,
    walled: u64,
    wall_s: f64,
    /// Two of its jobs.
    jobs: Vec<String>,
}

/// What the pass needs of the running front.
pub(crate) struct Doors<'a> {
    pub(crate) row_open: &'a dyn Fn(&str) -> Result<bool, String>,
    /// Opens a row, naming the path in the project that a commit closing it touches.
    pub(crate) file: &'a mut dyn FnMut(&Filing, Option<&str>) -> Result<String, String>,
}

/// The command's key, and the words a row shows; None when the job is no test suite.
fn command_of(kind: &str, argv: &[Value]) -> Option<(String, String)> {
    let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
    let said = words.join(" ");
    let lower = said.to_lowercase();
    if matches!(kind, "browser" | "timed-test" | "load") || NOT_SUITES.iter().any(|w| lower.contains(w)) {
        return None;
    }
    if !matches!(kind, "test" | "suite" | "pre-gate") && !RUNNERS.iter().any(|w| lower.contains(w)) {
        return None;
    }
    // A commit, a number or a temporary name does not make another command of it.
    let (mut same, mut run) = (String::with_capacity(said.len()), String::new());
    for c in said.chars().chain(std::iter::once('\0')) {
        if c.is_ascii_alphanumeric() {
            run.push(c);
            continue;
        }
        let number = !run.is_empty() && run.chars().any(|c| c.is_ascii_digit()) && (run.len() >= 7 || run.chars().all(|c| c.is_ascii_digit()));
        same.push_str(if number { "#" } else { &run });
        run.clear();
        same.push(c);
    }
    let key = fleetd_infra::crypto::sha256_hex(same.as_bytes())[..16].to_owned();
    let shown: String = said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    Some((key, shown))
}

/// Read the days of `[from, today)` that the book does not hold yet.
fn read_days(db: &rusqlite::Connection, ids: &[&String], project: &mut Project, from: i64, today: i64) -> rusqlite::Result<()> {
    let Some(first) = (from..today).find(|d| !project.days.contains_key(d)) else { return Ok(()) };
    let mut new: BTreeMap<i64, Day> = (first..today).filter(|d| !project.days.contains_key(d)).map(|d| (d, Day::default())).collect();
    let record = crate::fab_share::record_spec_key();
    let mut stmt = db.prepare(&format!(
        "SELECT f.job_id, f.exit_code, f.stamp,
                json_extract(CAST(s.spec AS TEXT), '$.{record}.work_kind.kind', '$.{record}.cpu_s', '$.{record}.kind_use.wall_s', '$.{record}.command')
         FROM finished_jobs f CROSS JOIN job_specs s ON s.project_id=f.project_id AND s.job_id=f.job_id
         WHERE f.project_id=?1 AND f.stamp>=?2 AND f.stamp<?3"
    ))?;
    for id in ids {
        let mut rows = stmt.query(rusqlite::params![id, first * DAY_S + DAY_AT_S, today * DAY_S + DAY_AT_S])?;
        while let Some(row) = rows.next()? {
            let stamp: i64 = row.get(2)?;
            let Some(day) = new.get_mut(&(stamp - DAY_AT_S).div_euclid(DAY_S)) else { continue };
            let said: Option<String> = row.get(3)?;
            let Some(said) = said.and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok()) else { continue };
            let [kind, core, wall, argv] = said.as_slice() else { continue };
            let Some((key, words)) = argv.as_array().and_then(|argv| command_of(kind.as_str().unwrap_or_default(), argv)) else { continue };
            let (job, exit): (String, Option<i64>) = (row.get(0)?, row.get(1)?);
            day.jobs += 1;
            let runs = day.commands.entry(key.clone()).or_default();
            runs.n += 1;
            match core.as_f64() {
                Some(core) => {
                    runs.core_s += core;
                    day.core_s += core;
                }
                None => day.unread += 1,
            }
            if exit == Some(0) {
                if let Some(core) = core.as_f64() {
                    (runs.ok, runs.ok_core_s) = (runs.ok + 1, runs.ok_core_s + core);
                }
                if let Some(wall) = wall.as_f64() {
                    (runs.walled, runs.wall_s) = (runs.walled + 1, runs.wall_s + wall);
                }
            }
            if runs.jobs.len() < 2 {
                runs.jobs.push(job);
            }
            project.words.entry(key).or_insert(words);
        }
    }
    for day in new.values_mut() {
        day.commands.retain(|_, runs| runs.n >= 2);
    }
    project.days.append(&mut new);
    Ok(())
}

/// One command, or all of them, now and in the best week.
#[derive(Debug, Clone, PartialEq)]
struct Growth {
    /// Empty: all repeated test commands together.
    key: String,
    now: f64,
    best: f64,
    /// Core-hours a day it costs more.
    more_core_h: f64,
    said: String,
    jobs: Vec<String>,
}

fn weeks(today: i64) -> impl Iterator<Item = std::ops::Range<i64>> {
    let last = today - NOW_DAYS;
    (today - KEPT_DAYS + 7..=last).map(|end| end - 7..end)
}

fn read_day(day: &Day) -> bool {
    day.jobs > 0 && day.unread as f64 <= UNREAD_MOST * day.jobs as f64
}

/// The sum of one command's runs over these days.
fn sum(project: &Project, days: std::ops::Range<i64>, key: &str) -> Runs {
    let mut all = Runs::default();
    for runs in project.days.range(days).filter(|(_, d)| read_day(d)).filter_map(|(_, d)| d.commands.get(key)) {
        all.n += runs.n;
        all.core_s += runs.core_s;
        all.ok += runs.ok;
        all.ok_core_s += runs.ok_core_s;
        all.walled += runs.walled;
        all.wall_s += runs.wall_s;
        all.jobs.extend(runs.jobs.iter().cloned());
    }
    all
}

/// Test core-minutes a landed change over the read days of this range, with the core-hours and the landed changes a day;
/// None with fewer than `days_least` read days or `lands_least` landed changes on them.
fn a_land(project: &Project, lands: &BTreeMap<i64, u64>, days: std::ops::Range<i64>, days_least: usize, lands_least: u64) -> Option<(f64, f64, f64)> {
    let read: Vec<(&i64, &Day)> = project.days.range(days).filter(|(_, d)| read_day(d)).collect();
    let landed: u64 = read.iter().filter_map(|(day, _)| lands.get(day)).sum();
    if read.len() < days_least || landed < lands_least {
        return None;
    }
    let (n, core): (f64, f64) = (read.len() as f64, read.iter().map(|(_, d)| d.core_s).sum());
    Some((core / 60.0 / landed as f64, core / 3600.0 / n, landed as f64 / n))
}

/// The total's line, and what grew: the total first when it grew, then each command, the dearest first. `lands` is the landed
/// changes of each day; Err: why they are not known, and then there is no total.
fn judge(project: &Project, lands: Result<&BTreeMap<i64, u64>, &str>, today: i64, times: f64) -> (String, Vec<Growth>) {
    let now_days = today - NOW_DAYS..today;
    let mut grew = Vec::new();
    let line = match lands {
        Err(why) => format!("no landed changes are known ({why}): no total"),
        Ok(lands) => match a_land(project, lands, now_days.clone(), 2, NOW_LANDS_LEAST) {
            None => format!("under {NOW_LANDS_LEAST} landed changes on read days now: no total"),
            Some((now, core_h, landed)) => {
                let said = format!("{now:.1} test core-minutes a landed change now ({core_h:.0} core-hours, {landed:.0} landed a day)");
                // A best week is a full one: core time recorded on every day of it.
                let best = weeks(today).filter_map(|w| a_land(project, lands, w, 7, WEEK_LANDS_LEAST)).min_by(|a, b| a.0.total_cmp(&b.0));
                match best {
                    None => format!("{said}; no earlier full week of {WEEK_LANDS_LEAST} landed changes to compare"),
                    Some((best, best_core_h, best_landed)) => {
                        let line = format!("{said}; best week {best:.1} ({best_core_h:.0} core-hours, {best_landed:.0} landed a day)");
                        let more = (now - best) * landed / 60.0;
                        if now >= times * best && more >= CORE_H_LEAST {
                            grew.push(Growth { key: String::new(), now, best, more_core_h: more, said: line.clone(), jobs: Vec::new() });
                        }
                        line
                    }
                }
            }
        },
    };
    let mut commands = Vec::new();
    let keys: std::collections::BTreeSet<&String> = project.days.range(now_days.clone()).flat_map(|(_, d)| d.commands.keys()).collect();
    for key in keys {
        let here = sum(project, now_days.clone(), key);
        if here.ok < RUNS_LEAST {
            continue;
        }
        let days = project.days.range(now_days.clone()).filter(|(_, d)| read_day(d)).count().max(1) as f64;
        let then: Vec<Runs> = weeks(today).map(|w| sum(project, w, key)).collect();
        let core = here.ok_core_s / here.ok as f64;
        let core_best = then.iter().filter(|r| r.ok >= RUNS_LEAST).map(|r| (r.ok_core_s / r.ok as f64, r)).min_by(|a, b| a.0.total_cmp(&b.0));
        let wall = (here.walled >= RUNS_LEAST).then(|| here.wall_s / here.walled as f64);
        let wall_best = then.iter().filter(|r| r.walled >= RUNS_LEAST).map(|r| r.wall_s / r.walled as f64).min_by(f64::total_cmp);
        let Some((core_best, best_runs)) = core_best else { continue };
        let more = (core - core_best).max(0.0) * here.n as f64 / days / 3600.0;
        let core_grew = core >= times * core_best && more >= COMMAND_CORE_H_LEAST;
        let wall_grew = matches!((wall, wall_best), (Some(w), Some(b)) if w >= times * b && w - b >= WALL_S_LEAST);
        if core_grew || wall_grew {
            let walls = match (wall, wall_best) {
                (Some(w), Some(b)) => format!(", {w:.0} s of wall against {b:.0} s"),
                _ => String::new(),
            };
            let said = format!(
                "a run takes {:.1} core-minutes against {:.1} in its best week{walls}; {:.0} runs a day now. Best-week jobs: {}",
                core / 60.0,
                core_best / 60.0,
                here.n as f64 / days,
                best_runs.jobs.iter().take(2).cloned().collect::<Vec<_>>().join(", ")
            );
            let jobs = here.jobs.iter().rev().take(3).cloned().collect();
            commands.push(Growth { key: key.clone(), now: core, best: core_best, more_core_h: more, said, jobs });
        }
    }
    commands.sort_by(|a, b| b.more_core_h.total_cmp(&a.more_core_h));
    grew.extend(commands);
    (line, grew)
}

/// The path a row names, so a commit can close it: of the words of the project's landing tests and then of the commands that
/// grew, the first file under `scripts/`, else the first file or crate folder, that stands on its main.
fn named_path(project: &fleetd_gates::projects::Project, texts: &[&str]) -> Option<String> {
    let tree = project.files().ok()?;
    let crate_of = |name: &str| {
        let manifest = format!("/{name}/Cargo.toml");
        tree.iter().find_map(|f| f.strip_suffix("/Cargo.toml").filter(|_| f.ends_with(&manifest)).map(str::to_owned))
    };
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || "_./-".contains(c))).map(|w| w.trim_start_matches("./").to_owned()).collect()
    };
    let all: Vec<String> = texts.iter().flat_map(|t| words(t)).collect();
    let file = |w: &&String| w.contains('.') && tree.contains(w.as_str());
    all.iter().find(|w| w.starts_with("scripts/") && file(w)).cloned().or_else(|| {
        texts.iter().find_map(|text| {
            let words = words(text);
            let package = words.iter().position(|w| w == "-p").and_then(|at| words[at + 1..].iter().find(|w| !w.is_empty()));
            package.and_then(|name| crate_of(name)).or_else(|| words.iter().find(file).cloned())
        })
    })
}

/// The row for what grew. The total's row names its three dearest commands, so a lead sees whether they run more or longer.
fn filing(project: &Project, name: &str, lead: &str, grew: &Growth, today: i64, times: f64, now: i64) -> Filing {
    let words = |key: &str| project.words.get(key).map_or("", String::as_str);
    let (title, what) = if grew.key.is_empty() {
        let mut dearest: Vec<(&String, Runs)> =
            project.words.keys().map(|k| (k, sum(project, today - NOW_DAYS..today, k))).filter(|(_, r)| r.n > 0).collect();
        dearest.sort_by(|a, b| b.1.core_s.total_cmp(&a.1.core_s));
        let top: Vec<String> = dearest
            .iter()
            .take(3)
            .map(|(k, r)| {
                let then = weeks(today).map(|w| sum(project, w, k)).filter(|r| r.n > 0).map(|r| r.core_s / r.n as f64 / 60.0).min_by(f64::total_cmp);
                let then = then.map_or_else(|| "new".to_owned(), |t| format!("{t:.1} at best"));
                format!(
                    "\n- {:.0} runs a day of {:.1} core-minutes ({then}), jobs {}: {}",
                    r.n as f64 / NOW_DAYS as f64,
                    r.core_s / r.n as f64 / 60.0,
                    r.jobs.iter().rev().take(3).cloned().collect::<Vec<_>>().join(", "),
                    words(k)
                )
            })
            .collect();
        (format!("the tests of {name} cost {:.1} core-minutes a landed change, {:.1} in their best recent week", grew.now, grew.best), format!("{}. The dearest commands now:{}", grew.said, top.concat()))
    } else {
        let short: String = words(&grew.key).chars().take(60).collect();
        (format!("a test command of {name} costs more than in its best recent week: {short}"), format!("Command: {}\nJobs now: {}. {}", words(&grew.key), grew.jobs.join(", "), grew.said))
    };
    // No slash: a ref with one reads as a path, and no commit touches this.
    let cause = format!("testtime:{name}:{}", if grew.key.is_empty() { "total" } else { &grew.key });
    Filing {
        event_id: format!("{cause}/{now}"),
        cause,
        title,
        act: "read the jobs named in the comment, and cut what runs twice, waits or is set up again for every test".into(),
        note: format!(
            "{what}\nRead from Fab's job records over the last {NOW_DAYS} whole days against the best 7 days of the {KEPT_DAYS} before today. Nothing is refused or slowed by this row. Never take a test out because it was never red. A row opens when cost reaches {times} times the best recent week. Close with what you did, or with why the cost is right."
        ),
        priority: "P2".into(),
        project: name.to_owned(),
        owner: lead.to_owned(),
        due: "24h".into(),
    }
}

/// The registered checkout that holds most of each id's recent commits: one `git cat-file` a checkout. Of checkouts that
/// hold as many (two copies of one repository), the one that lands through the door, else the shortest name.
fn name_them(db: &rusqlite::Connection, global: &Path, ids: &[String], now: i64) -> Result<BTreeMap<String, String>, String> {
    let mut tips: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let record = crate::fab_share::record_spec_key();
    let mut stmt = db
        .prepare(&format!(
            "SELECT json_extract(CAST(s.spec AS TEXT), '$.{record}.tip') FROM finished_jobs f CROSS JOIN job_specs s ON s.project_id=f.project_id AND s.job_id=f.job_id
             WHERE f.project_id=?1 AND f.stamp>=?2 ORDER BY f.stamp DESC LIMIT 100"
        ))
        .map_err(|e| e.to_string())?;
    for id in ids {
        let said = stmt.query_map(rusqlite::params![id, now - 7 * DAY_S], |r| r.get::<_, Option<String>>(0)).map_err(|e| e.to_string())?;
        let mut of: Vec<String> = said.filter_map(Result::ok).flatten().filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_hexdigit())).collect();
        of.sort();
        of.dedup();
        of.truncate(20);
        tips.insert(id, of);
    }
    let asked: String = tips.values().flatten().map(|t| format!("{t}\n")).collect();
    let mut held: BTreeMap<&str, (usize, String)> = BTreeMap::new();
    let mut projects = fleetd_gates::projects::all(global)?;
    projects.sort_by_key(|p| (!p.lands, p.name.len()));
    for project in projects {
        let (name, path) = (&project.name, &project.checkout);
        let mut git = std::process::Command::new("git");
        git.arg("-C").arg(path).args(["cat-file", "--batch-check"]).env("GIT_NO_LAZY_FETCH", "1").env("GIT_CONFIG_GLOBAL", "/dev/null");
        git.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        let Ok(mut child) = git.spawn() else { continue };
        // The words fit the pipe (some hundred commits), so writing them all before reading cannot stand still.
        if let Some(mut to) = child.stdin.take() {
            let _ = to.write_all(asked.as_bytes());
        }
        let Ok(said) = child.wait_with_output() else { continue };
        let said = String::from_utf8_lossy(&said.stdout);
        let have: std::collections::BTreeSet<&str> = said.lines().filter(|l| !l.ends_with(" missing")).filter_map(|l| l.split(' ').next()).collect();
        for (id, of) in &tips {
            let hits = of.iter().filter(|t| have.contains(t.as_str())).count();
            if hits > held.get(id).map_or(0, |h| h.0) {
                held.insert(id, (hits, name.clone()));
            }
        }
    }
    Ok(held.into_iter().map(|(id, (_, name))| (id.to_owned(), name)).collect())
}

/// How many times its best a project's cost may be before a row: fixed at 1.5.
fn growth_times(_fab_home: &Path, _name: &str) -> f64 {
    GROWTH
}

/// One pass: read the days not yet read, judge each project, and open at most one row for each. `dry` opens none. Answers
/// one line a project.
pub(crate) fn pass(global: &Path, fab_home: &Path, fabd: &Path, now: i64, dry: bool, doors: Doors<'_>) -> Result<Vec<String>, String> {
    let at = global.join("testtime.json");
    let mut book: Book = match fleetd_infra::fs::read_regular(&at) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", at.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Book::default(),
        Err(e) => return Err(format!("{}: {e}", at.display())),
    };
    let keep = |book: &Book| -> Result<(), String> {
        let text = serde_json::to_vec(book).map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(&at, &text, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", at.display()))
    };
    let db = rusqlite::Connection::open_with_flags(fabd, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("{}: {e}", fabd.display()))?;
    db.busy_timeout(std::time::Duration::from_secs(8)).map_err(|e| e.to_string())?;
    let today = (now - DAY_AT_S).div_euclid(DAY_S);
    let ids: Vec<String> = {
        let mut stmt = db.prepare("SELECT DISTINCT project_id FROM finished_jobs").map_err(|e| e.to_string())?;
        let said = stmt.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?;
        said.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    };
    let unnamed: Vec<String> = ids.iter().filter(|id| book.ids.get(*id).is_none_or(|n| n.name.is_empty() && now - n.asked >= DAY_S)).cloned().collect();
    if !unnamed.is_empty() {
        let mut names = name_them(&db, global, &unnamed, now)?;
        for id in unnamed {
            let name = names.remove(&id).unwrap_or_default();
            book.ids.insert(id, Named { name, asked: now });
        }
    }
    let mut by_name: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for id in &ids {
        if let Some(named) = book.ids.get(id).filter(|n| !n.name.is_empty()) {
            by_name.entry(named.name.clone()).or_default().push(id);
        }
    }
    let home = global.parent().unwrap_or(global);
    let registered = fleetd_gates::projects::all(global)?;
    let mut lines = Vec::new();
    // An id no registered checkout answers for is named while it still has jobs, so none drops out by silence.
    let mut ran = db.prepare("SELECT 1 FROM finished_jobs WHERE project_id=?1 AND stamp>=?2 LIMIT 1").map_err(|e| e.to_string())?;
    let mut lost = Vec::new();
    for id in ids.iter().filter(|id| book.ids.get(*id).is_none_or(|n| n.name.is_empty())) {
        if ran.exists(rusqlite::params![id, now - NOW_DAYS * DAY_S]).map_err(|e| e.to_string())? {
            lost.push(id.as_str());
        }
    }
    drop(ran);
    if !lost.is_empty() {
        lines.push(format!("not measured, no registered checkout holds their commits: {}", lost.join(", ")));
    }
    for (name, ids) in by_name {
        let project = book.projects.entry(name.clone()).or_default();
        read_days(&db, &ids, project, today - KEPT_DAYS, today).map_err(|e| format!("{name}: fabd's records did not read: {e}"))?;
        project.days.retain(|d, _| *d >= today - KEPT_DAYS);
        let kept: std::collections::BTreeSet<&String> = project.days.values().flat_map(|d| d.commands.keys()).collect();
        project.words.retain(|k, _| kept.contains(k));
        project.named.retain(|_, when| now - *when < AGAIN_S);
        // Each project's days are kept as they are read, so a pass cut off part way goes on from there.
        keep(&book)?;
        let Some(project) = book.projects.get_mut(&name) else { continue };
        if project.days.values().all(|d| d.jobs == 0) {
            continue;
        }
        let times = growth_times(fab_home, &name);
        let registered = registered.iter().find(|p| p.name == name);
        let since = (today - KEPT_DAYS) * DAY_S + DAY_AT_S;
        let lands = registered.ok_or_else(|| "it is registered no more".to_owned()).and_then(|p| p.landed_since(since)).map(|at| {
            at.into_iter().fold(BTreeMap::new(), |mut days, at| {
                *days.entry((at - DAY_AT_S).div_euclid(DAY_S)).or_insert(0_u64) += 1;
                days
            })
        });
        let (line, grew) = judge(project, lands.as_ref().map_err(String::as_str), today, times);
        let Some(grew) = grew.into_iter().find(|g| !project.named.contains_key(&g.key)) else {
            lines.push(format!("{name}: {line}; no row"));
            continue;
        };
        if let Some((row, when)) = &project.row {
            // A row whose state does not read holds its project's next one, never another project's.
            if (doors.row_open)(row).unwrap_or(true) || now - when < NEXT_S {
                lines.push(format!("{name}: {line}; {row} is its row for now"));
                continue;
            }
        }
        let lead = fleetd_seats::duty::project_lead(global, &name).ok().flatten().or_else(|| fleetd_gates::escalation::escalation_seat(home, fab_home, &registered?.checkout));
        let Some(lead) = lead else {
            lines.push(format!("{name}: {line}; grew, and no lead is named to get the row"));
            continue;
        };
        let filing = filing(project, &name, &lead, &grew, today, times, now);
        let command = if grew.key.is_empty() {
            let mut now: Vec<(f64, &str)> = project.words.iter().map(|(k, w)| (sum(project, today - NOW_DAYS..today, k).core_s, w.as_str())).collect();
            now.sort_by(|a, b| b.0.total_cmp(&a.0));
            now.into_iter().take(3).map(|(_, w)| w).collect()
        } else {
            vec![project.words.get(&grew.key).map_or("", String::as_str)]
        };
        let landing = registered.map_or("", |p| p.tests.as_str());
        let texts: Vec<&str> = if grew.key.is_empty() { std::iter::once(landing).chain(command).collect() } else { command };
        let path = registered.and_then(|p| named_path(p, &texts));
        if dry {
            lines.push(format!("{name}: {line}; would open for {lead}: {} ({})\n{}", filing.title, path.as_deref().unwrap_or("no path"), filing.note));
            continue;
        }
        match (doors.file)(&filing, path.as_deref()) {
            Ok(row) => {
                lines.push(format!("{name}: {line}; opened {row} for {lead}"));
                project.row = Some((row, now));
                project.named.insert(grew.key, now);
                keep(&book)?;
            }
            // One project's refused row does not stop the next project's.
            Err(why) => lines.push(format!("{name}: {line}; the row for {lead} was not opened: {why}")),
        }
    }
    keep(&book)?;
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second project is measured from the same records as the first, and its row goes to that project's lead.
    #[test]
    fn a_second_project_is_measured_and_its_row_goes_to_that_projects_lead() {
        let dir = std::env::temp_dir().join(format!("testtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (global, fab_home, fabd) = (dir.join("fleet/_global"), dir.join("fab"), dir.join("fabd.sqlite3"));
        std::fs::create_dir_all(&global).unwrap();
        let db = rusqlite::Connection::open(&fabd).unwrap();
        db.execute_batch(
            "PRAGMA synchronous=OFF;
             CREATE TABLE finished_jobs(project_id TEXT, job_id TEXT, exit_code INTEGER, stamp INTEGER);
             CREATE TABLE job_specs(project_id TEXT, job_id TEXT, spec BLOB);",
        )
        .unwrap();
        let mut registry = serde_json::Map::new();
        let today = 20_000_i64;
        let now = today * DAY_S + DAY_AT_S + 3600;
        // "busier" runs four times the jobs for four times the landed changes: it works more, and its tests cost the same.
        for (name, slower, busier) in [("busier", 1.0, 4), ("first", 1.0, 1), ("second", 4.0, 1)] {
            let repo = dir.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            let git = |args: &[&str], input: &str| {
                let mut git = std::process::Command::new("git");
                git.arg("-C").arg(&repo).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
                git.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
                let mut child = git.spawn().unwrap();
                child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success(), "git {args:?}: {out:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "-q"], "");
            let mut stream = String::new();
            for day in today - 14..today {
                let times = if day >= today - NOW_DAYS { busier } else { 1 };
                for land in 0..6 * times {
                    let at = day * DAY_S + DAY_AT_S + land;
                    stream.push_str(&format!("commit refs/heads/main\ncommitter t <t@t> {at} +0000\ndata <<E\n{name}\nE\n\n"));
                }
            }
            stream.push_str(&format!("commit refs/heads/main\ncommitter t <t@t> {now} +0000\ndata <<E\n{name}\nE\nM 644 inline rust/crates/{name}/Cargo.toml\ndata <<E\n[package]\nE\n\n"));
            git(&["fast-import", "--quiet"], &stream);
            let tip = git(&["rev-parse", "refs/heads/main"], "");
            registry.insert(name.into(), serde_json::json!({"path": repo}));
            std::fs::create_dir_all(fab_home.join(name)).unwrap();
            let lead = serde_json::json!({fleetd_gates::escalation::KEY: format!("{name}-lead")});
            std::fs::write(fab_home.join(name).join("settings.json"), lead.to_string()).unwrap();
            for day in today - 14..today {
                let now_day = day >= today - NOW_DAYS;
                for run in 0..30 * if now_day { busier } else { 1 } {
                    let core = if now_day { 600.0 * slower } else { 600.0 };
                    let job = format!("job_{name}_{day}_{run}");
                    let record = serde_json::json!({"tip": tip, "cpu_s": core, "kind_use": {"wall_s": core / 4.0}, "command": ["cargo", "test", "-p", name]});
                    let spec = serde_json::json!({crate::fab_share::record_spec_key(): record});
                    db.execute("INSERT INTO finished_jobs VALUES (?1,?2,0,?3)", rusqlite::params![format!("prj_{name}"), job, day * DAY_S + DAY_AT_S + run]).unwrap();
                    db.execute("INSERT INTO job_specs VALUES (?1,?2,?3)", rusqlite::params![format!("prj_{name}"), job, spec.to_string().into_bytes()]).unwrap();
                }
            }
        }
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": registry}).to_string()).unwrap();
        let filed = std::cell::RefCell::new(Vec::<(String, String, String)>::new());
        let mut file = |f: &Filing, path: Option<&str>| {
            assert_eq!(path, Some("rust/crates/second"), "a commit of this folder closes the row");
            filed.borrow_mut().push((f.project.clone(), f.owner.clone(), f.note.clone()));
            Ok("task/7".to_owned())
        };
        let lines = pass(&global, &fab_home, &fabd, now, false, Doors { row_open: &|_| Ok(true), file: &mut file }).unwrap();
        let first = filed.borrow().clone();
        assert_eq!(first.len(), 1, "{lines:?}");
        assert_eq!((first[0].0.as_str(), first[0].1.as_str()), ("second", "second-lead"), "{lines:?}");
        assert!(first[0].2.contains("cargo test -p second") && first[0].2.contains("job_second_"), "{}", first[0].2);
        // The open row holds the next one back.
        let again = pass(&global, &fab_home, &fabd, now + 60, false, Doors { row_open: &|_| Ok(true), file: &mut file }).unwrap();
        assert_eq!(filed.borrow().len(), 1, "{again:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
