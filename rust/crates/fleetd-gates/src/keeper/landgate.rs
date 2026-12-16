//! The gen5 suite: scripts/land's own gate, never a second suite definition here.
//!
//! gen3's keeper judged a tree's Python test modules (`tests/**/test*.py`, run by body.py). A gen5 tree is a Rust and Go
//! workspace with none: its whole suite is the land gate, `scripts/land-gate` on fab building the tree's own go/client
//! (gen3's client vendored at its pin), the very run every gen5 land's `check: suite` step gates (scripts/land points 2 and 3b). A tree
//! that holds `scripts/land` and `scripts/land-gate` and no Python test module is judged by one part, [`MODULE`], whose
//! job is `scripts/land --baseline SHA` in the keeper's checkout: main's own gate at SHA, with scripts/land's gate
//! command, input, fab placement, infrastructure retries and red verification, its verdict cached in the land queue's
//! baseline store, so the land's next red on that main subtracts against the run the keeper judged and no gate runs twice.
//!
//! Its answer, on stdout:
//!   `land-baseline: SHA green|red job JOB|cached`, then scripts/land's itemize lines (`I NAME` a named failure,
//!   `U WHAT` one the land-gate protocol could not name), or
//!   `land-baseline: SHA none WHY` (no verdict: the module is unread, never green).
//! A named failure is the red id `land-gate.NAME` (so [`super::pass::module_of`] maps it to the one module); an unnamed
//! one is the module itself red, its diagnostic the `U` lines, as body.py reads a crash.
//!
//! A red is one run's word on a loaded node, and the answer may be that run's, cached by the land queue (12-12: main
//! 5c5527b1dc read red on duty01_heap_census in job_c91df52111d57bc9cc3c00d3 on gate-host-b beside two other gates, passed in
//! job_f7f41c40e93c071ae8bbbde7 on gate-host-c, yet the keeper published it "confirmed alone", routed it and staged a revert;
//! a forced pass re-read the same cached run). So every named Cargo red is confirmed by a fresh run of that test alone,
//! [`confirm_argv`] (`scripts/land --confirm SHA`): red when it fails again, flaky when it passes alone, and unread when
//! nothing reads it. A red part that names no failure (a crash, a part cut off or cancelled, an infrastructure fault)
//! is the module unread, never red. A clippy, check, Go or doc red no alone run can read stays red on first sight
//! ([`JudgeSeen::first_sight`]), and the verdict says so. Each run's job is asked of fab for its node and isolation.

use super::conf::Conf;
use super::pass::{JobOutput, JobRunner, JudgeSeen};
use crate::land::git::{self, short};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// The one module of a gen5 suite.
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

/// Whether a pass's groups are the gen5 suite (its one module, whatever subset a pass filtered them to).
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

/// Seconds the job keeps free at the end of its wall, for scripts/land's own steps around its gates (the gen3-client
/// export, the worktree, the red's verification).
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

/// gen5's judge: one `scripts/land --baseline` job at `sha`, read into the pass's evidence, and for a red that names Cargo
/// tests, one fresh `scripts/land --confirm` job that runs them alone ([`confirm`]).
pub(crate) fn judge(top: &Path, sha: &str, conf: &Conf, runner: &dyn JobRunner) -> JudgeSeen {
    // scripts/land bounds each gate attempt itself (LAND_TIMEOUT_S, LAND_GATE_INFRA_RETRIES); this is the keeper's own
    // ceiling on the whole answer, the wall a gen3 part had.
    let wall = Duration::from_secs((conf.part_wall_s + conf.queue_allowance_s).max(60) as u64);
    let ans = runner.run_job(&argv(top, sha, wall), wall);
    let mut seen = JudgeSeen::default();
    let cached = answered_cached(&ans.text, sha);
    // A verdict stands only on the answer's own exit 0 (scripts/land --baseline exits 0 for green and red, 2 for none): a
    // green line from a run that then failed, or was cut off at the wall, is no verdict (the 4-blockers lane's
    // authoritative-terminal-state rule, lane/gen5-keeper-4blockers-1207 baa2b7d4bd, for this path).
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
