//! The clock-ahead leg: once a day the keeper asks fab for one background job that runs main's suite
//! `tasks.trunk_keeper.clock_ahead_days` ahead (scripts/clock-ahead/suite), so a test that a date alone turns red
//! is known before that date turns every land red.
//!
//! It judges nothing. The pass submits the job and goes on; a later pass reads its answer. The record is a file of its own
//! ([`RECORD`]), so neither main's verdict nor a land reads it. A test it names is reported to the task door under the test's
//! own cause (`fab task report`: the same test on a later day counts on the open row), owned by the seat that wrote the test.
//! No answer is UNKNOWN, never green, and the programs that kept today's clock are part of every answer.

use super::conf::Conf;
use super::pass::{seat_of, try_pass_lock, JobRunner};
use super::plan::FAB;
use super::state::{read_json_object, write_json_atomic};
use crate::land::git::{self, short};
use fleetd_infra::time::civil_from_days;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::Duration;

/// The leg's own record, beside the keeper's.
const RECORD: &str = ".state/trunk-keeper.clock-ahead.json";
const LOCK: &str = ".state/trunk-keeper.clock-ahead.lock";
/// What the job runs; a main without it is asked nothing.
const SUITE: &str = "scripts/clock-ahead/suite";
const HEAD: &str = "clock-ahead: ";
const DAY_S: f64 = 86_400.0;
/// The bound of one fab client call, each a short answer about a job that runs elsewhere (a submit ships the commit).
const CALL_S: u64 = 300;
/// A job fab says nothing of is asked about again for this long, over a restart of fabd or the hub, then given up.
const SILENT_S: f64 = DAY_S;
/// How a runner ends a call that its bound cut off (ProcessRunner).
const OVERDUE: i32 = 124;
/// A named test's task is due this many days after it is named, inside any ahead span longer than a week.
const DUE_DAYS: i64 = 7;
/// Programs that kept today's clock, as many as a note names; the record keeps them all.
const STILL_NAMED: usize = 5;

/// The end of the suite's output.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer {
    ran: u64,
    /// The rerun words of each test that a date turns red.
    bombs: Vec<String>,
    /// Reds nothing read alone.
    unread: Vec<String>,
    /// Programs that kept today's clock, each with why.
    still: Vec<String>,
}

/// The answer for `sha`, or why there is none. An answer cut before its last line is none.
fn read(text: &str, sha: &str) -> Result<Answer, String> {
    let lines: Vec<&str> = text.lines().collect();
    // The last word is the job's own: a red test of this very leg prints either line earlier in the same log.
    let at = lines.iter().rposition(|l| l.starts_with("clock-ahead: verdict ") || l.starts_with("clock-ahead: no verdict: ")).ok_or("the job's log holds no verdict")?;
    if let Some(why) = lines[at].strip_prefix("clock-ahead: no verdict: ") {
        return Err(why.trim().to_owned());
    }
    let words: Vec<&str> = lines[at].split_whitespace().collect();
    let ran = match words[..] {
        [_, "verdict", _, of, "ran", ran, ..] if of == sha => ran.parse::<u64>().ok().filter(|n| *n > 0),
        _ => None,
    }
    .ok_or_else(|| format!("its verdict does not read as this commit's: {}", lines[at]))?;
    let mut got = Answer { ran, ..Answer::default() };
    for line in &lines[at + 1..] {
        match line.split_once(' ') {
            Some(("B", w)) => got.bombs.push(w.to_owned()),
            Some(("U", w)) => got.unread.push(w.to_owned()),
            Some(("M", w)) => got.still.push(w.to_owned()),
            _ if *line == "clock-ahead: done" => return Ok(got),
            _ => {}
        }
    }
    Err("its verdict is cut short".into())
}

/// The test a rerun's words name, and the folder its source is in.
fn test_of(rerun: &str) -> (String, String) {
    let words: Vec<&str> = rerun.split_whitespace().collect();
    if words.first() == Some(&"go") {
        let name = words.iter().find_map(|w| w.strip_prefix('^')).unwrap_or("").trim_end_matches('$');
        return (name.to_owned(), "checks".into());
    }
    let package = words.iter().position(|w| *w == "-p").and_then(|i| words.get(i + 1)).copied().unwrap_or("");
    (words.last().copied().unwrap_or("").to_owned(), format!("rust/crates/{package}"))
}

/// Who wrote the test: its commit, that commit's author and seat, each as git says it.
fn author(top: &Path, sha: &str, rerun: &str, conf: &Conf, state_dir: &Path) -> Option<(String, String, Option<String>)> {
    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let (name, folder) = test_of(rerun);
    let word = if folder == "checks" { "func" } else { "fn" };
    let look = format!("-S{word} {}(", name.rsplit("::").next().unwrap_or(&name));
    let ran = git::run(top, &["log", "--reverse", "--format=%H%x09%an", &look, sha, "--", &folder], bound, &[]);
    let (commit, who) = ran.ok().then(|| ran.out.lines().next()?.split_once('\t')).flatten()?;
    Some((commit.to_owned(), who.trim().to_owned(), seat_of(top, commit, bound, state_dir)))
}

fn fab(words: &[&str]) -> Vec<String> {
    std::iter::once(FAB).chain(words.iter().copied()).map(str::to_owned).collect()
}

fn text<'a>(rec: &'a Map<String, Value>, key: &str) -> &'a str {
    rec.get(key).and_then(Value::as_str).unwrap_or("")
}

fn field<'a>(rec: &'a Map<String, Value>, key: &str) -> &'a Value {
    rec.get(key).unwrap_or(&Value::Null)
}

fn date(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Reports one named test: the row's id, or the door's refusal. A seat the door will not take as owner gives way to the
/// escalation seat, and the note still names the author.
/// The due date is the record's, never this moment's: the door takes one event id for one request, so an ask repeated after
/// midnight must read the same.
fn report(rec: &Map<String, Value>, bomb: &Map<String, Value>, project: &str, conf: &Conf, runner: &dyn JobRunner) -> Result<String, (bool, String)> {
    let (rerun, sha, job, days) = (text(bomb, "rerun"), text(rec, "sha"), text(rec, "job"), rec.get("days").and_then(Value::as_i64).unwrap_or(0));
    let (name, _) = test_of(rerun);
    let still: Vec<&str> = rec.get("still").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let note = format!(
        "{name} is red with the clock {days} days ahead and green at today's, alone both times, on main {} ({job}). Written by {} in {}. \
Programs that kept today's clock in that run: {}{}",
        short(sha), text(bomb, "author"), short(text(bomb, "commit")), still.len(),
        still.iter().take(STILL_NAMED).fold(String::new(), |all, s| format!("{all}; {s}"))
    );
    let rerun_words = if rerun.starts_with("go ") { rerun.to_owned() } else { format!("scripts/test-workspace --only '{rerun}'") };
    let act = format!("give {name} its own clock or a date relative to now; red then green: scripts/clock-ahead/run +{days} {rerun_words}");
    let title = format!("{name} turns red by itself within {days} days");
    let due = date(rec.get("read_day").and_then(Value::as_i64).unwrap_or(0) + DUE_DAYS);
    let mut owners: Vec<&str> = [text(bomb, "seat"), conf.escalation_seat.as_str()].into_iter().filter(|s| !s.is_empty()).collect();
    owners.dedup();
    let mut why = "neither the test's seat nor an escalation seat is known".to_owned();
    for owner in owners {
        let argv = fab(&[
            "task", "report", "--producer", "--cause", &format!("clock-ahead:{name}"), "--event-id", &format!("{job}:{name}:{owner}"),
            "--priority", "P1", "--project", project, "--note", &note, "--act", &act, "--due", &due, "--owner", owner, "--", &title,
        ]);
        let ans = runner.run_job(&argv, Duration::from_secs(CALL_S));
        let row = ans.text.split(|c: char| c.is_whitespace() || c == ':').find(|w| {
            w.strip_prefix("task/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        match row {
            Some(id) if ans.code == 0 => return Ok(id.to_owned()),
            _ if ans.code == OVERDUE => return Err((true, "the task door did not answer".into())),
            _ => why = ans.text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("no answer").trim().chars().take(200).collect(),
        }
    }
    Err((false, why))
}

/// Files every named test that has no row yet. A refusal is told once and asked again by the next pass; a door that does not
/// answer ends this pass's filing, so its bound is waited out once and main's next verdict is not held for each test.
fn file(rec: &mut Map<String, Value>, project: &str, conf: &Conf, runner: &dyn JobRunner) {
    let mut bombs = rec.get("bombs").and_then(Value::as_array).cloned().unwrap_or_default();
    for bomb in bombs.iter_mut().filter_map(Value::as_object_mut).filter(|b| text(b, "task").is_empty()) {
        match report(rec, bomb, project, conf, runner) {
            Ok(id) => drop(bomb.insert("task".into(), json!(id))),
            Err((true, why)) => {
                bomb.insert("why".into(), json!(why));
                break;
            }
            Err((false, why)) => {
                if bomb.get("told") != Some(&json!(true)) {
                    let seat = conf.escalation_seat.as_str();
                    let room = if conf.room.is_empty() { project } else { conf.room.as_str() };
                    let said = format!(
                        "[ACT] trunk keeper: {} goes red by date within {} days on main {} and its task was refused ({why}). Written by {} ({}). Asked again each pass.",
                        text(bomb, "rerun"), field(rec, "days"), short(text(rec, "sha")), text(bomb, "author"), text(bomb, "seat")
                    );
                    let bound = Duration::from_secs(conf.notification_timeout_s.max(1) as u64);
                    let refused = runner.post_notice(room, &said, (!seat.is_empty()).then_some(seat), bound);
                    bomb.insert("told".into(), json!(refused.is_none()));
                }
                bomb.insert("why".into(), json!(why));
            }
        }
    }
    rec.insert("bombs".into(), Value::Array(bombs));
}

/// Reads the job the record waits on; what it says goes into the record once it has ended. A call fab does not answer (its
/// daemon restarts at a release, the hub reboots) is no word on the job: it is asked again until [`SILENT_S`] of silence.
fn collect(top: &Path, state_dir: &Path, rec: &mut Map<String, Value>, now: f64, conf: &Conf, runner: &dyn JobRunner) {
    let bound = Duration::from_secs(CALL_S);
    let job = text(rec, "job").to_owned();
    let got = runner.run_job(&fab(&["job", "get", &job]), bound);
    let doc = got.text.find('{').and_then(|at| serde_json::Deserializer::from_str(&got.text[at..]).into_iter::<Value>().next()).and_then(Result::ok);
    let (state, log) = match doc.filter(|d| d["job_id"] == job.as_str()) {
        Some(d) if d["terminal"] == true => (d["state"].as_str().unwrap_or("UNKNOWN").to_owned(), Some(runner.run_job(&fab(&["job", "log", &job]), bound)).filter(|l| l.code == 0)),
        // It is still queued or running.
        Some(_) => return drop(rec.remove("silent_since")),
        None => ("UNREAD".to_owned(), None),
    };
    let answer = match log {
        Some(log) => read(&log.text, text(rec, "sha")).map_err(|why| format!("{job} ended {state}: {why}")),
        None => {
            let since = rec.get("silent_since").and_then(Value::as_f64).unwrap_or(now);
            if now - since < SILENT_S {
                return drop(rec.insert("silent_since".into(), json!(since)));
            }
            Err(format!("fab gave no answer about {job} ({state}) for {} h", SILENT_S / 3600.0))
        }
    };
    rec.remove("silent_since");
    match answer {
        Err(why) => drop(rec.insert("unknown".into(), json!(why))),
        Ok(a) => {
            let sha = text(rec, "sha").to_owned();
            let bombs: Vec<Value> = a.bombs.iter().map(|rerun| {
                let (commit, who, seat) = author(top, &sha, rerun, conf, state_dir).unwrap_or(("UNKNOWN".into(), "UNKNOWN".into(), None));
                json!({"rerun": rerun, "commit": commit, "author": who, "seat": seat})
            }).collect();
            rec.insert("ran".into(), json!(a.ran));
            rec.insert("bombs".into(), Value::Array(bombs));
            rec.insert("unread".into(), json!(a.unread));
            rec.insert("still".into(), json!(a.still));
        }
    }
    rec.insert("read_day".into(), json!((now / DAY_S) as i64));
    rec.insert("ended".into(), json!(true));
}

/// One pass's share of the leg: read the job in flight, file what it named, and once a day ask for the next.
pub(crate) fn step(top: &Path, project: &str, state_dir: &Path, conf: &Conf, tip: Option<&str>, now: f64, runner: &dyn JobRunner) -> Result<Vec<String>, String> {
    if conf.clock_ahead_days == 0 {
        return Ok(Vec::new());
    }
    let Some(_guard) = try_pass_lock(state_dir, LOCK)? else { return Ok(Vec::new()) };
    let path = state_dir.join(RECORD);
    let mut rec = read_json_object(&path, "the clock-ahead record")?;
    let before = rec.clone();
    let today = (now / DAY_S) as i64;
    let ended = |r: &Map<String, Value>| r.get("ended") == Some(&json!(true));
    if !text(&rec, "job").is_empty() && !ended(&rec) {
        collect(top, state_dir, &mut rec, now, conf, runner);
        if ended(&rec) {
            // What was read is kept before anything is filed from it, so a pass cut off here files the same words later.
            write_json_atomic(&path, &Value::Object(rec.clone()))?;
        }
    }
    if ended(&rec) {
        file(&mut rec, project, conf, runner);
    }
    if rec != before {
        write_json_atomic(&path, &Value::Object(rec.clone()))?;
    }
    let idle = rec.is_empty() || (ended(&rec) && rec.get("day").and_then(Value::as_i64) != Some(today));
    // An ask whose job id never came back is asked again under its own key: the same key is the same job.
    let asked = !rec.is_empty() && !ended(&rec) && text(&rec, "job").is_empty();
    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let new = tip.filter(|t| idle && git::run(top, &["cat-file", "-e", &format!("{t}:{SUITE}")], bound, &[]).ok());
    let mut lines = status(state_dir);
    if new.is_none() && !asked {
        return Ok(lines);
    }
    if let Some(sha) = new {
        let last = rec;
        rec = Map::from_iter([("day".to_owned(), json!(today)), ("sha".into(), json!(sha)), ("days".into(), json!(conf.clock_ahead_days))]);
        // The last answer stays readable while the next one runs, without the one before it.
        let kept: Map<String, Value> = last.into_iter().filter(|(k, _)| k != "last").collect();
        if !kept.is_empty() {
            rec.insert("last".into(), Value::Object(kept));
        }
        write_json_atomic(&path, &Value::Object(rec.clone()))?;
    }
    let (sha, days) = (text(&rec, "sha").to_owned(), format!("+{}", field(&rec, "days")));
    let ans = runner.run_job(
        &fab(&[
            "test", "--repo", &top.to_string_lossy(), "--ref", &sha, "--key", &format!("clock-ahead/{sha}/{}/{days}", field(&rec, "day")),
            "--priority", "background", "--compiler-use", "rust", "--cores", &format!("{}:{}", conf.cores_min.min(conf.cores), conf.cores),
            "--wall-min", &conf.clock_ahead_wall_min.to_string(), "--detach", "--", "bash", SUITE, &days,
        ]),
        Duration::from_secs(CALL_S),
    );
    let id = ans.text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).find(|w| w.starts_with("job_") && w.len() > 4);
    lines.push(match id {
        Some(id) if ans.code == 0 => {
            rec.insert("job".into(), json!(id));
            write_json_atomic(&path, &Value::Object(rec.clone()))?;
            format!("{HEAD}main {} {days} days ahead is {id}", short(&sha))
        }
        _ => format!("{HEAD}UNKNOWN: fab took no job ({}); asked again next pass", ans.text.lines().last().unwrap_or("no answer").trim()),
    });
    Ok(lines)
}

/// What the last ended run said, for `fab ci trunk` and each pass; nothing before the first ends.
pub(crate) fn status(state_dir: &Path) -> Vec<String> {
    let rec = match read_json_object(&state_dir.join(RECORD), "the clock-ahead record") {
        Ok(r) => r,
        Err(why) => return vec![format!("{HEAD}UNKNOWN: {why}")],
    };
    let ended = |r: &&Map<String, Value>| r.get("ended") == Some(&json!(true));
    let Some(r) = Some(&rec).filter(ended).or_else(|| rec.get("last").and_then(Value::as_object).filter(ended)) else { return Vec::new() };
    let of = format!("main {} +{} days ({} of {})", short(text(r, "sha")), field(r, "days"), text(r, "job"), date(field(r, "day").as_i64().unwrap_or(0)));
    if !text(r, "unknown").is_empty() {
        return vec![format!("{HEAD}UNKNOWN on {of}: {}", text(r, "unknown"))];
    }
    let rows = |k: &str| r.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let (bombs, unread, still) = (rows("bombs"), rows("unread"), rows("still"));
    let mut out = vec![format!(
        "{HEAD}{of}: {} test(s) ran, {} go red by date, {} red(s) not read alone; {} program(s) kept today's clock. No verdict on main.",
        field(r, "ran"), bombs.len(), unread.len(), still.len()
    )];
    for b in bombs.iter().filter_map(Value::as_object) {
        let row = if text(b, "task").is_empty() { format!("no task yet: {}", text(b, "why")) } else { text(b, "task").to_owned() };
        out.push(format!("  by date {} ({row}, {})", test_of(text(b, "rerun")).0, text(b, "seat")));
    }
    out.extend(unread.iter().filter_map(Value::as_str).map(|u| format!("  not read alone {u}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn an_answer_is_this_commits_whole_one_that_ran_tests_or_none() {
        let whole = format!("clock-ahead: verdict +30 {SHA} ran 9 red 2 bombs 1\nB -p a --lib -- --exact m::t\nU go x\nM /a/b: static\nclock-ahead: done\n");
        let got = read(&whole, SHA).unwrap();
        assert_eq!((got.ran, got.bombs, got.unread, got.still), (9, vec!["-p a --lib -- --exact m::t".into()], vec!["go x".into()], vec!["/a/b: static".into()]));
        assert!(read(whole.trim_end().trim_end_matches("clock-ahead: done"), SHA).unwrap_err().contains("cut short"));
        assert!(read(&whole, &"f".repeat(40)).is_err());
        assert!(read(&whole.replace("ran 9", "ran 0"), SHA).is_err());
        assert_eq!(read("clock-ahead: no verdict: the build broke\nclock-ahead: done\n", SHA), Err("the build broke".into()));
        // A red test of this leg prints a stub's words before the job's own.
        assert_eq!(read(&format!("clock-ahead: no verdict: a stub\nclock-ahead: done\n{whole}"), SHA).unwrap().ran, 9);
    }

    #[test]
    fn a_rerun_names_its_test_and_where_it_is_written() {
        assert_eq!(test_of("-p a-b --test t -- --exact m::t"), ("m::t".into(), "rust/crates/a-b".into()));
        assert_eq!(test_of("go -C checks test -run ^TestX$ ."), ("TestX".into(), "checks".into()));
    }
}
