//! Its answer, on stdout:
//!   `land-baseline: SHA green|red job JOB|cached`, then scripts/land's itemize lines (`I NAME` a named failure,
//!   `U WHAT` one the land-gate protocol could not name), or
//!   `land-baseline: SHA none WHY` (no verdict: the module is unread, never green).
//! A named failure is the red id `land-gate.NAME` (so [`super::pass::module_of`] maps it to the one module); an unnamed
//! one is the module itself red, its diagnostic the `U` lines, as body.py reads a crash.

use super::conf::Conf;
use super::pass::{JobOutput, JobRunner, JudgeSeen};
use crate::land::git::{self, short};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub(crate) const MODULE: &str = "land-gate";
/// The files that make a tree's suite scripts/land's gate.
const GATE_FILES: [&str; 2] = ["scripts/land", "scripts/land-gate"];
/// The head of `scripts/land --baseline`'s answer.
const HEAD: &str = "land-baseline: ";
/// The head of `scripts/land --confirm`'s answer.
const CONFIRM_HEAD: &str = "land-confirm: ";
/// How long the keeper waits on fab for one job's record (its node and isolation).
const JOB_GET_S: u64 = 60;
/// The bytes of scripts/land's stderr a job keeps (its argv's `tail -c`).
pub(crate) const STDERR_TAIL: usize = 65536;
/// How much of an unnamed failure, or of a no-verdict answer, the verdict keeps.
const DIAGNOSTIC_CHARS: usize = 600;

/// Whether the tree at `sha` is judged by scripts/land's gate: it holds both [`GATE_FILES`].
pub(crate) fn holds(top: &Path, sha: &str, bound: Duration) -> Result<bool, String> {
    let mut args = vec!["ls-tree", "--name-only", sha, "--"];
    args.extend(GATE_FILES);
    let ran = git::run(top, &args, bound, &[]);
    if !ran.ok() {
        return Err(format!("git ls-tree at {}: {}", short(sha), ran.said(200)));
    }
    let listed: Vec<&str> = ran.out.lines().map(str::trim).collect();
    Ok(GATE_FILES.iter().all(|f| listed.contains(f)))
}

pub(crate) fn is_suite(groups: &[(Vec<String>, Vec<String>)]) -> bool {
    let mut mods = groups.iter().flat_map(|(_, ms)| ms.iter());
    mods.next().is_some_and(|m| m == MODULE) && mods.all(|m| m == MODULE)
}

/// The job: the checkout's scripts/land, from the checkout (scripts/land reads its repo, remote and queue from there).
/// Its stderr carries the whole gate log as the fab client streams it; the runner stops reading a stream at
/// JOB_OUTPUT_CAP, and a writer past that blocks on the full pipe until the wall kills the gate. So only stderr's last
/// [`STDERR_TAIL`] bytes come back (the answer itself is on stdout).
///
/// The keeper ends a job at its wall with SIGKILL to the whole group, which no trap survives, so a gate's fab job would
/// run on with nobody to cancel it. scripts/land bounds each gate attempt itself (`timeout LAND_TIMEOUT_S`, whose TERM the
/// floored fab client traps to cancel its job, --cancel-on-exit), so the job hands it attempts that all end inside the
/// wall: [`land_bounds`].
pub(crate) fn argv(top: &Path, sha: &str, wall: Duration) -> Vec<String> {
    door_argv(top, sha, wall, "--baseline")
}

/// The confirm job: `scripts/land --confirm SHA`, each Cargo test main's cached red at SHA names run again alone, fresh.
pub(crate) fn confirm_argv(top: &Path, sha: &str, wall: Duration) -> Vec<String> {
    door_argv(top, sha, wall, "--confirm")
}

fn door_argv(top: &Path, sha: &str, wall: Duration, door: &str) -> Vec<String> {
    let (timeout_s, retries) = land_bounds(wall);
    vec![
        "bash".into(),
        "-c".into(),
        format!(
            r#"cd "$1" && LAND_TIMEOUT_S="$3" LAND_GATE_INFRA_RETRIES="$4" exec bash scripts/land {door} "$2" 2> >(tail -c {STDERR_TAIL} >&2)"#
        ),
        "keeper-land-gate".into(),
        top.to_string_lossy().into_owned(),
        sha.to_owned(),
        timeout_s.to_string(),
        retries.to_string(),
    ]
}

pub(crate) const WALL_MARGIN_S: u64 = 300;
/// Gate attempts per answer: the first and one infrastructure retry.
const ATTEMPTS: u64 = 2;

/// (LAND_TIMEOUT_S, LAND_GATE_INFRA_RETRIES) for a job under `wall`: every attempt, each bounded by LAND_TIMEOUT_S,
/// ends WALL_MARGIN_S before the keeper's kill.
pub(crate) fn land_bounds(wall: Duration) -> (u64, u64) {
    let per = wall.as_secs().saturating_sub(WALL_MARGIN_S) / ATTEMPTS;
    (per.max(60), ATTEMPTS - 1)
}

/// One read of `scripts/land --baseline`'s answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reading {
    Green { job: Option<String> },
    Red { job: Option<String>, named: Vec<String>, unnamed: Vec<String> },
    NoVerdict { why: String },
}

/// The answer for `sha` in a job's text, or None when the text holds none (the job did not run to an answer).
pub(crate) fn read(text: &str, sha: &str) -> Option<Reading> {
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|l| l.strip_prefix(HEAD).is_some_and(|rest| rest.split(' ').next() == Some(sha)))?;
    let rest = &lines[at][HEAD.len() + sha.len()..];
    let mut words = rest.split_whitespace();
    let word = words.next()?;
    let job = || match (words.clone().next(), words.clone().nth(1)) {
        (Some("job"), Some(j)) if j != "cached" => Some(j.to_owned()),
        _ => None,
    };
    match word {
        "green" => Some(Reading::Green { job: job() }),
        "red" => {
            let job = job();
            let (mut named, mut unnamed) = (Vec::new(), Vec::new());
            for l in &lines[at + 1..] {
                if let Some(n) = l.strip_prefix("I ") {
                    named.push(n.to_owned());
                } else if let Some(u) = l.strip_prefix("U ") {
                    unnamed.push(u.to_owned());
                } else {
                    break;
                }
            }
            if named.is_empty() && unnamed.is_empty() {
                unnamed.push("scripts/land cached a red that names no failure".into());
            }
            Some(Reading::Red { job, named, unnamed })
        }
        "none" => Some(Reading::NoVerdict { why: rest.trim_start().strip_prefix("none").unwrap_or("").trim().to_owned() }),
        _ => None,
    }
}

/// One read of `scripts/land --confirm`'s answer: each named failure's alone outcome.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Confirm {
    Read { job: Option<String>, outcomes: BTreeMap<String, Outcome> },
    NoReading { why: String },
}

/// What a fresh alone run said of one named failure.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Outcome {
    /// Its own libtest line said FAILED again.
    Failed,
    /// Its own libtest line said ok.
    Passed,
    /// No alone run read it.
    Unread,
}

/// The confirm answer for `sha` in a job's text, or None when the text holds none.
pub(crate) fn read_confirm(text: &str, sha: &str) -> Option<Confirm> {
    let lines: Vec<&str> = text.lines().collect();
    let at = lines.iter().position(|l| l.strip_prefix(CONFIRM_HEAD).is_some_and(|rest| rest.split(' ').next() == Some(sha)))?;
    let rest = &lines[at][CONFIRM_HEAD.len() + sha.len()..];
    let mut words = rest.split_whitespace();
    match words.next()? {
        "job" => {
            let job = words.next().filter(|j| *j != "none").map(str::to_owned);
            let mut outcomes = BTreeMap::new();
            for l in &lines[at + 1..] {
                let (word, name) = match l.split_once(' ') {
                    Some(("F", n)) => (Outcome::Failed, n),
                    Some(("P", n)) => (Outcome::Passed, n),
                    Some(("U", n)) => (Outcome::Unread, n),
                    _ => break,
                };
                outcomes.insert(name.to_owned(), word);
            }
            Some(Confirm::Read { job, outcomes })
        }
        "none" => Some(Confirm::NoReading { why: rest.trim_start().strip_prefix("none").unwrap_or("").trim().to_owned() }),
        _ => None,
    }
}

/// Whether the baseline answer for `sha` came from the land queue's cache (`... job JOB cached` or `job cached`).
fn answered_cached(text: &str, sha: &str) -> bool {
    text.lines()
        .filter_map(|l| l.strip_prefix(HEAD))
        .find(|rest| rest.split(' ').next() == Some(sha))
        .is_some_and(|rest| rest.split_whitespace().any(|w| w == "cached"))
}

/// Whether a named failure is a libtest test an alone run can read (`bin:src::name`); a clippy, check, Go or doc item
/// is not.
fn reruns_alone(name: &str) -> bool {
    !["clippy:", "check:", "go:", "doc:"].iter().any(|p| name.starts_with(p))
}

fn job_seen(seen: &mut JudgeSeen, job: Option<String>) {
    if let Some(j) = job.filter(|j| !seen.jobs.contains(j)) {
        seen.jobs.push(j);
    }
}

/// fab's record of `job`: (its node, its isolation as "network shared, pid private"), each None when fab does not say.
fn job_place(runner: &dyn JobRunner, job: &str) -> (Option<String>, Option<String>) {
    let argv = [super::plan::FAB, "job", "get", job].map(str::to_owned);
    let ans = runner.run_job(&argv, Duration::from_secs(JOB_GET_S));
    let doc = (ans.code == 0)
        .then(|| ans.text.find('{'))
        .flatten()
        .and_then(|at| serde_json::Deserializer::from_str(&ans.text[at..]).into_iter::<Value>().next())
        .and_then(Result::ok);
    let Some(doc) = doc else { return (None, None) };
    let word = |k: &str| doc.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let node = word("node").or_else(|| word("assigned_host"));
    let isolation = doc.get("isolation").and_then(Value::as_object).map(|iso| {
        iso.iter().map(|(k, v)| format!("{k} {}", v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect::<Vec<_>>().join(", ")
    });
    (node, isolation.filter(|s| !s.is_empty()))
}

/// Records one run the reading rests on: its job, the node and isolation fab names for it, and (when errored) why.
fn run_seen_with_error(seen: &mut JudgeSeen, runner: &dyn JobRunner, role: &str, job: Option<String>, cached: bool, error: Option<&str>) {
    let (node, isolation) = job.as_deref().map_or((None, None), |j| job_place(runner, j));
    job_seen(seen, job.clone());
    if let Some(n) = &node {
        seen.nodes.insert(n.clone());
        if error.is_none() {
            let into = if role == "confirm" || role == "confirm-retry" { &mut seen.confirm_nodes } else { &mut seen.module_nodes };
            into.insert(MODULE.to_owned(), n.clone());
        }
    }
    let mut row = json!({"role": role, "job": job, "node": node, "isolation": isolation, "cached": cached});
    if let Some(err) = error {
        row["error"] = json!(bounded(err));
    }
    seen.runs.push(row);
}

fn run_seen(seen: &mut JudgeSeen, runner: &dyn JobRunner, role: &str, job: Option<String>, cached: bool) {
    run_seen_with_error(seen, runner, role, job, cached, None);
}

fn bounded(s: &str) -> String {
    s.chars().take(DIAGNOSTIC_CHARS).collect()
}

fn last_line(ans: &JobOutput) -> &str {
    ans.text.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output")
}

fn hold_unread(seen: &mut JudgeSeen, why: String) {
    let module = MODULE.to_owned();
    seen.unread.insert(module.clone());
    seen.ran_unread.insert(module.clone());
    let why = match seen.diagnostics.get(&module) {
        Some(prev) => format!("{prev}; {why}"),
        None => why,
    };
    seen.diagnostics.insert(module, bounded(&why));
}

pub(crate) fn judge(top: &Path, sha: &str, conf: &Conf, runner: &dyn JobRunner) -> JudgeSeen {
    let wall = Duration::from_secs((conf.part_wall_s + conf.queue_allowance_s).max(60) as u64);
    let ans = runner.run_job(&argv(top, sha, wall), wall);
    let mut seen = JudgeSeen::default();
    let cached = answered_cached(&ans.text, sha);
    let reading = match read(&ans.text, sha) {
        Some(Reading::Green { .. } | Reading::Red { .. }) if ans.code != 0 => {
            Some(Reading::NoVerdict { why: format!("its answer came with exit {}, not 0", ans.code) })
        }
        r => r,
    };
    match reading {
        Some(Reading::Green { job }) => run_seen(&mut seen, runner, "first", job, cached),
        Some(Reading::Red { job, named, unnamed }) => {
            run_seen(&mut seen, runner, "first", job, cached);
            if !unnamed.is_empty() {
                // A red part that names no failure is a part no run read to its end: UNREAD, never a red to route.
                hold_unread(&mut seen, format!("a red part names no failure, so the module is unread: {}", unnamed.join("; ")));
            }
            let ids: Vec<(String, String)> = named.into_iter().map(|n| { let id = format!("{MODULE}.{n}"); (n, id) }).collect();
            for (_, id) in &ids {
                seen.raw_red.insert(id.clone());
            }
            if !ids.is_empty() {
                confirm(&mut seen, top, sha, wall, runner, &ids);
            }
        }
        Some(Reading::NoVerdict { why }) => {
            hold_unread(&mut seen, format!("scripts/land --baseline {} gave no verdict: {why}", short(sha)));
        }
        None => {
            let last = last_line(&ans).to_owned();
            hold_unread(&mut seen, format!("scripts/land --baseline {} answered nothing (exit {}): {last}", short(sha), ans.code));
        }
    }
    seen
}

/// The confirm: one fresh job runs every named Cargo red alone. Each is red only when its own line says FAILED again,
/// flaky when it says ok, and unread (the module with it) when nothing reads it; a red no alone run can read (clippy,
/// check, Go, doc) stays red on first sight. An alone run that errors or prints no line for a wanted test is recorded
/// as an errored run with its reason and re-run once so transient confirm failures settle PASS or RED instead of
/// leaving main stuck at UNKNOWN.
fn confirm(seen: &mut JudgeSeen, top: &Path, sha: &str, wall: Duration, runner: &dyn JobRunner, ids: &[(String, String)]) {
    let wanted: Vec<&(String, String)> = ids.iter().filter(|(n, _)| reruns_alone(n)).collect();
    let mut settled: BTreeMap<String, Outcome> = BTreeMap::new();
    let mut last_err: Option<String> = None;
    if !wanted.is_empty() {
        for attempt in 0..2 {
            let role = if attempt == 0 { "confirm" } else { "confirm-retry" };
            let ans = runner.run_job(&confirm_argv(top, sha, wall), wall);
            match read_confirm(&ans.text, sha) {
                Some(Confirm::Read { job, outcomes }) if ans.code == 0 => {
                    // A name read FAILED alone stays red: the retry only reads what an earlier run left unread.
                    for (name, outcome) in &outcomes {
                        if matches!(outcome, Outcome::Failed | Outcome::Passed) && !matches!(settled.get(name), Some(Outcome::Failed)) {
                            settled.insert(name.clone(), *outcome);
                        }
                    }
                    let missing: Vec<&str> = wanted
                        .iter()
                        .filter(|(n, _)| !matches!(outcomes.get(n), Some(Outcome::Failed | Outcome::Passed)))
                        .map(|(_, id)| id.as_str())
                        .collect();
                    if missing.is_empty() {
                        run_seen(seen, runner, role, job, false);
                        break;
                    }
                    let reason = if job.is_none() {
                        format!("no alone run executed (scripts/land --confirm returned job none) for {}", missing.join(" "))
                    } else {
                        format!("alone run printed no line for {}", missing.join(" "))
                    };
                    run_seen_with_error(seen, runner, role, job, false, Some(&reason));
                    last_err = Some(reason);
                    if wanted.iter().all(|(n, _)| matches!(settled.get(n), Some(Outcome::Failed | Outcome::Passed))) {
                        break;
                    }
                }
                Some(Confirm::Read { job, .. }) => {
                    let reason = format!("its confirm answered with exit {}, not 0", ans.code);
                    run_seen_with_error(seen, runner, role, job, false, Some(&reason));
                    last_err = Some(reason);
                }
                Some(Confirm::NoReading { why }) => {
                    let reason = format!("its confirm gave no reading: {why}");
                    run_seen_with_error(seen, runner, role, None, false, Some(&reason));
                    last_err = Some(reason);
                }
                None => {
                    let reason = format!("its confirm answered nothing (exit {}): {}", ans.code, last_line(&ans));
                    run_seen_with_error(seen, runner, role, None, false, Some(&reason));
                    last_err = Some(reason);
                }
            }
        }
    }
    let mut held = Vec::new();
    for (name, id) in ids {
        match settled.get(name) {
            Some(Outcome::Failed) => {
                seen.red.insert(id.clone());
            }
            Some(Outcome::Passed) => {
                seen.flaky.insert(id.clone());
            }
            _ if !reruns_alone(name) => {
                seen.red.insert(id.clone());
                seen.first_sight.insert(id.clone());
            }
            _ => held.push(id.as_str()),
        }
    }
    if !held.is_empty() {
        let why = last_err.unwrap_or_else(|| "its alone run printed no line for it".into());
        let text = format!("raw red {} not independently confirmed: {why}", held.join(" "));
        seen.host_issues.insert(MODULE.to_owned(), bounded(&text));
        hold_unread(seen, text);
    }
}


// --------------------------------------------------------------------------- the door: a keeper revert as a p0 ticket

/// The tag the keeper's door jobs carry (argv[3]), so a runner tells them from a gate job.
pub(crate) const DOOR_TAG: &str = "keeper-revert-door";

/// The revert is the keeper's own commit-tree commit, on no ref of the destination, so the door publishes it under
/// the ticket's own ref (LAND_PUBLISH_UNPUBLISHED=1, scripts/land's publish check). Without it the door refused
/// every keeper revert at enqueue ("is not published on URL and LAND_PUBLISH_UNPUBLISHED=0", exit 2, no ticket),
/// which the keeper read as an uncertain answer and re-proved and re-queued each pass: a red main never reverted.
pub(crate) fn queue_argv(top: &Path, sha: &str, subject: &str, seat: &str) -> Vec<String> {
    door_verb(
        top,
        &[sha, subject, seat],
        r#"FLEET_CHAT_NAME="$4" LAND_PRIORITY=p0 LAND_PUBLISH_UNPUBLISHED=1 exec bash scripts/land --queue "$2" -m "$3""#,
    )
}

/// `scripts/land --withdraw TICKET REASON`: the keeper takes its own revert ticket back once main no longer needs it.
pub(crate) fn withdraw_argv(top: &Path, ticket: &str, reason: &str, seat: &str) -> Vec<String> {
    door_verb(top, &[ticket, reason, seat], r#"FLEET_CHAT_NAME="$4" exec bash scripts/land --withdraw "$2" "$3""#)
}

fn door_verb(top: &Path, args: &[&str; 3], tail: &str) -> Vec<String> {
    let mut argv = vec![
        "bash".into(),
        "-c".into(),
        format!(r#"cd "$1" && {tail} 2> >(tail -c {STDERR_TAIL} >&2)"#),
        DOOR_TAG.into(),
        top.to_string_lossy().into_owned(),
    ];
    argv.extend(args.iter().map(|a| (*a).to_owned()));
    argv
}

/// What the door said to a keeper revert's --queue.
#[derive(Debug, PartialEq)]
pub(crate) enum Door {
    /// Queued as `ticket`; `answer` is the file its RESULT line will be written to, when the door named one.
    Queued { ticket: String, answer: Option<String> },
    /// The waiter answered at enqueue (an early conflict, a preflight red, a refusal) or the tip is on main already.
    Answered { word: String, line: String },
    /// No ticket and no answer: its waiter may still run.
    Unread(String),
}

/// One read of `scripts/land --queue SHA`: `QUEUED SHA TICKET` (with `its RESULT follows in PATH` on stderr), or a
/// `RESULT WORD SHA ...` line, else unread.
pub(crate) fn read_queue(text: &str, code: i32, sha: &str) -> Door {
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if words.next() != Some("QUEUED") || words.next() != Some(sha) {
            continue;
        }
        let Some(ticket) = words.next().filter(|t| valid_ticket(t)) else { continue };
        let answer = text
            .lines()
            .find_map(|l| l.split_once("its RESULT follows in ").map(|(_, p)| p.trim()))
            .and_then(|p| results_path(p, ticket));
        return Door::Queued { ticket: ticket.to_owned(), answer };
    }
    if let Some(line) = text.lines().find(|l| l.starts_with("RESULT ")) {
        let word = line.split_whitespace().nth(1).unwrap_or("").to_owned();
        return Door::Answered { word, line: bounded(line) };
    }
    let last = text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    Door::Unread(format!("scripts/land --queue {} gave no ticket (exit {code}): {}", short(sha), bounded(last)))
}

/// scripts/land valid_ticket_id.
fn valid_ticket(t: &str) -> bool {
    t.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The file a ticket's RESULT lands in: the queue's results/TICKET, named as such or found beside the waiter's logs/.
fn results_path(said: &str, ticket: &str) -> Option<String> {
    let path = Path::new(said);
    let parent = path.parent()?;
    match parent.file_name()?.to_str()? {
        "results" if path.file_name()?.to_str()? == ticket => Some(said.to_owned()),
        "logs" => Some(parent.parent()?.join("results").join(ticket).to_string_lossy().into_owned()),
        _ => None,
    }
}

/// What the land door says of a revert ticket it queued.
#[derive(Debug, PartialEq)]
pub(crate) enum DoorSaid {
    /// Its RESULT: the word (pushed, already, red, conflict, withdrawn, ...) and the line.
    Answered { word: String, line: String },
    /// Still queued: its ticket is in the queue's tickets/ and nothing answered it yet.
    Waits,
    /// No answer anywhere and no ticket queued: the answer is lost, never "waits".
    Lost(String),
}

/// The door's answer to `ticket`, whose RESULT the door said lands in `answer` (the queue's results/TICKET).
/// results/TICKET is the waiter's mailbox, removed once its waiter read it (scripts/land's turn loop, `rm -f
/// "$q/results/$id"`), so a red or conflict is gone from there by the next keeper pass. The record that outlives
/// the waiter is the queue's land_runs.jsonl row, which answer() appends after it links the RESULT and before it
/// unlinks the ticket (record_land_run: `ticket`, `tip`, `outcome`, `detail`). So the ticket is looked at first:
/// one gone at that look was answered (or withdrawn, or moved to the attic, each with its row) before it, and its
/// row is there to read.
pub(crate) fn door_answer(answer: Option<&Path>, ticket: &str) -> DoorSaid {
    let Some(answer) = answer else {
        return DoorSaid::Lost(format!("its revert ticket {ticket} names no RESULT file to read"));
    };
    let Some(q) = answer.parent().and_then(Path::parent) else {
        return DoorSaid::Lost(format!("its revert ticket {ticket} names no queue: {}", answer.display()));
    };
    let tickets = q.join("tickets");
    let live = [ticket.to_owned(), format!(".{ticket}")].iter().any(|t| tickets.join(t).symlink_metadata().is_ok());
    if let Some((word, line)) = result_file(answer).or_else(|| land_run(&q.join("land_runs.jsonl"), ticket)) {
        return DoorSaid::Answered { word, line };
    }
    if live {
        return DoorSaid::Waits;
    }
    DoorSaid::Lost(format!(
        "the land door lost the answer to its revert ticket {ticket}: no RESULT in {}, no row in {}, and no ticket queued",
        answer.display(),
        q.join("land_runs.jsonl").display()
    ))
}

/// A RESULT file's word and line, while its waiter has not read it yet.
fn result_file(path: &Path) -> Option<(String, String)> {
    let text = fleetd_infra::fs::read_regular(path).ok()?;
    let line = String::from_utf8_lossy(&text).lines().next()?.trim().to_owned();
    let word = line.strip_prefix("RESULT ")?.split_whitespace().next()?.to_owned();
    Some((word, bounded(&line)))
}

/// The last land_runs.jsonl row for `ticket`, as its RESULT line read: `RESULT OUTCOME TIP DETAIL`.
fn land_run(path: &Path, ticket: &str) -> Option<(String, String)> {
    let text = fleetd_infra::fs::read_regular(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    text.lines().rev().filter(|l| l.contains(ticket)).find_map(|l| {
        let row: Value = serde_json::from_str(l).ok()?;
        if row.get("ticket").and_then(Value::as_str) != Some(ticket) {
            return None;
        }
        let word = row.get("outcome").and_then(Value::as_str).filter(|w| !w.is_empty())?.to_owned();
        let field = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let line = format!("RESULT {word} {} {}", field("tip"), field("detail"));
        Some((word, bounded(line.trim_end())))
    })
}

// --------------------------------------------------------------------------- presence of a land-gate id in a tree

/// Whether the red id `land-gate.NAME` still names something in the tree at `sha`.
pub(crate) fn presence(top: &Path, sha: &str, name: &str, bound: Duration) -> Option<bool> {
    if name.starts_with("clippy:") || name.starts_with("check:") {
        return Some(true);
    }
    let (target, rest) = name.split_once(':')?;
    let (file, path) = rest.split_once("::")?;
    let leaf = path.rsplit("::").next()?;
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let target_ok = !target.is_empty()
        && !target.starts_with('-')
        && target.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let file_ok = !file.is_empty()
        && !file.starts_with('/')
        && file.ends_with(".rs")
        && file.split('/').all(|c| !c.is_empty() && c != "." && c != ".." && !c.starts_with('-'));
    if !target_ok || !word(leaf) || !file_ok || sha.starts_with('-') {
        return None;
    }
    let ls = git::run(top, &["ls-tree", "-r", "--name-only", "--end-of-options", sha, "--", "rust/crates"], bound, &[]);
    if !ls.ok() {
        return None;
    }
    let suffix = format!("/{file}");
    let crates: Vec<&str> = ls
        .out
        .lines()
        .filter_map(|l| l.strip_prefix("rust/crates/")?.strip_suffix(suffix.as_str()))
        .filter(|c| !c.is_empty() && !c.contains('/'))
        .collect();
    let target_norm = target.replace('-', "_");
    let named: Vec<&str> = crates.iter().copied().filter(|c| c.replace('-', "_") == target_norm).collect();
    let dirs: Vec<String> = if named.is_empty() { &crates } else { &named }.iter().map(|c| format!("rust/crates/{c}/")).collect();
    if dirs.is_empty() {
        return Some(false);
    }
    let needle = format!("fn {leaf}");
    let mut args = vec!["grep", "-q", "-F", "-w", "-e", needle.as_str(), "--end-of-options", sha, "--"];
    args.extend(dirs.iter().map(String::as_str));
    let ran = git::run(top, &args, bound, &[]);
    match ran.code {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The door argv, run as the keeper runs it (bash, no such variable inherited), must hand scripts/land that 1; and
    /// scripts/land's own check must still be the one this argv answers.
    #[test]
    fn the_door_argv_publishes_the_keepers_unpublished_revert() {
        let land = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../scripts/land")).expect("scripts/land");
        assert!(land.contains(r#"publish="${LAND_PUBLISH_UNPUBLISHED:-0}""#), "scripts/land's publish setting moved");
        assert!(land.contains(r#"if [ "$publish" != 1 ] && [ -z "${LAND_STACK_LANE:-}" ]; then"#), "scripts/land's publish check moved");
        assert!(land.contains("is not published on $url and LAND_PUBLISH_UNPUBLISHED=$publish"), "scripts/land's refusal moved");

        let top = std::env::temp_dir().join(format!("keeper-door-publish-{}", std::process::id()));
        std::fs::create_dir_all(top.join("scripts")).unwrap();
        std::fs::write(
            top.join("scripts/land"),
            "echo \"publish=${LAND_PUBLISH_UNPUBLISHED:-0} priority=${LAND_PRIORITY:-} seat=${FLEET_CHAT_NAME:-} argv=$*\"\n",
        )
        .unwrap();
        let argv = queue_argv(&top, SHA, "revert: land", "trunk-keeper");
        let out = std::process::Command::new(&argv[0]).args(&argv[1..]).env_remove("LAND_PUBLISH_UNPUBLISHED").output().unwrap();
        let _ = std::fs::remove_dir_all(&top);
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said} {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(said.trim(), format!("publish=1 priority=p0 seat=trunk-keeper argv=--queue {SHA} -m revert: land"));
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_green_answer_names_its_job_and_a_cached_one_none() {
        let text = format!("land: gating main itself\n{HEAD}{SHA} green job job_abc\n");
        assert_eq!(read(&text, SHA), Some(Reading::Green { job: Some("job_abc".into()) }));
        let text = format!("{HEAD}{SHA} green job cached\n");
        assert_eq!(read(&text, SHA), Some(Reading::Green { job: None }));
    }

    #[test]
    fn a_red_answer_keeps_named_and_unnamed_failures_and_stops_at_the_first_other_line() {
        let text = format!("{HEAD}{SHA} red job job_r\nI fleetd-gates:tests/x.rs::a\nU go-vet:go/replay exit 1\nland: noise\nI later\n");
        assert_eq!(
            read(&text, SHA),
            Some(Reading::Red {
                job: Some("job_r".into()),
                named: vec!["fleetd-gates:tests/x.rs::a".into()],
                unnamed: vec!["go-vet:go/replay exit 1".into()],
            })
        );
    }

    #[test]
    fn another_shas_answer_or_no_answer_is_none_and_a_no_verdict_keeps_its_why() {
        assert_eq!(read(&format!("{HEAD}{} green job j\n", "f".repeat(40)), SHA), None);
        assert_eq!(read("fab: REFUSED\n", SHA), None);
        assert_eq!(
            read(&format!("{HEAD}{SHA} none main's gate at x gave no verdict (exit 2)\n"), SHA),
            Some(Reading::NoVerdict { why: "main's gate at x gave no verdict (exit 2)".into() })
        );
    }

    #[test]
    fn every_land_attempt_ends_before_the_keepers_wall() {
        for wall_s in [4800u64, 2400, 900, 14_400] {
            let (t, r) = land_bounds(Duration::from_secs(wall_s));
            assert!((r + 1) * t + WALL_MARGIN_S <= wall_s, "wall {wall_s}: {t} s x {} attempts", r + 1);
            let a = argv(Path::new("/top"), SHA, Duration::from_secs(wall_s));
            assert_eq!(&a[6..], [t.to_string(), r.to_string()], "{a:?}");
            assert!(a[2].contains(r#"LAND_TIMEOUT_S="$3" LAND_GATE_INFRA_RETRIES="$4""#), "{a:?}");
        }
        assert_eq!(land_bounds(Duration::from_secs(4800)), (2250, 1));
    }

    #[test]
    fn the_suite_is_the_one_module_only() {
        assert!(is_suite(&[(vec![], vec![MODULE.into()])]));
        assert!(!is_suite(&[]));
        assert!(!is_suite(&[(vec![], vec![MODULE.into(), "tests.test_a".into()])]));
    }

    #[test]
    fn presence_accepts_hyphenated_binary_targets() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("landgate-presence-hyphen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _guard = Cleanup(dir.clone());
        std::fs::create_dir_all(dir.join("rust/crates/fleetd-fab/src/bin")).unwrap();
        std::fs::write(dir.join("rust/crates/fleetd-fab/src/bin/fabd-scoreboard-follow.rs"), "#[test]\nfn follows() {}\n").unwrap();
        let env = [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.invalid"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.invalid"),
        ];
        let bound = Duration::from_secs(30);
        assert!(git::run(&dir, &["init", "-q", "-b", "main"], bound, &env).ok());
        assert!(git::run(&dir, &["add", "-A"], bound, &env).ok());
        assert!(git::run(&dir, &["commit", "-qm", "init"], bound, &env).ok());
        let sha = git::run(&dir, &["rev-parse", "HEAD"], bound, &env).out.trim().to_owned();
        assert_eq!(presence(&dir, &sha, "fabd-scoreboard-follow:src/bin/fabd-scoreboard-follow.rs::follows", bound), Some(true));
        assert_eq!(presence(&dir, &sha, "fabd-scoreboard-follow:src/bin/fabd-scoreboard-follow.rs::missing", bound), Some(false));
        assert_eq!(presence(&dir, &sha, "-bad:src/bin/fabd-scoreboard-follow.rs::follows", bound), None);
    }
}
