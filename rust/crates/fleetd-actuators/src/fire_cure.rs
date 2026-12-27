//! It holds no checkout: the repo it reads is `fire.repo`. It lands nothing; what of a proven patch may go in by itself, cure_land.rs says.

use crate::fire::{FireConfig, FireHome, StepAnswer};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

pub const BRIDGE_MJS: &str = include_str!("fire_bridge.mjs");

/// One red the cure reads: main's own, or that of a change the landing engine refused or took out again (resident.rs `reds_in`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandRed {
    pub lane: String,
    pub tip: String,
    /// The run that showed the red: a Fab job, or the file its output is in when it ran in a room.
    pub job: String,
    /// The seat that handed the tip in: the author the verdict is told to.
    pub seat: String,
    /// The commit of main that brought the red, where the landing engine found it. Empty when not.
    pub guilty: String,
    /// Main as the tip was judged onto it; for main's own red its last green head.
    pub base: String,
    /// What was red: a test as PROGRAM:FILE::NAME, a part that does not compile as types:PART.
    pub ids: Vec<String>,
    /// When the engine wrote it down, in epoch seconds.
    pub at: i64,
    /// The engine's own runs, twice red, were of this very tip.
    pub there: bool,
    /// The commit the engine judged a change on its way in at: its tip merged onto `base`, in the engine's own store. Empty when
    /// the red is of `tip` itself.
    pub judged: String,
    /// The tests one change on main broke, each with the run that showed it and when its hunt ended: a cure names the change and
    /// takes the tests that are there, and what shows later has a cure of its own (resident.rs `owing`).
    pub each: Vec<(String, String, i64)>,
    /// Which cure of its change this is, after the first.
    pub nth: usize,
    /// The commit its run of reds on main began on: the cure that begins before a change is named is called by it, for the first
    /// red commit moves while the engine asks older ones.
    pub since: String,
}

/// The bridge a cure's step runs: the file `fire.bridge_path` names, else the one this release carries, written to
/// `<fire home>/bridge.mjs` when its bytes differ. Err is the plain no, naming the setting and the path.
pub fn bridge_path(setting_value: &str, fire_root: &Path) -> Result<PathBuf, String> {
    let named = setting_value.trim();
    if !named.is_empty() {
        let path = PathBuf::from(named);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("no bridge: {} is not a file (fire.bridge_path names it)", path.display()))
        };
    }
    let path = fire_root.join("bridge.mjs");
    // fail-open-allow: an unreadable copy is a copy to write again, which the write below does; its own error is the no.
    if std::fs::read(&path).ok().as_deref() != Some(BRIDGE_MJS.as_bytes()) {
        crate::atomic_write(&path, BRIDGE_MJS.as_bytes(), true)
            .map_err(|e| format!("no bridge: the shipped bridge did not write to {} ({e})", path.display()))?;
    }
    Ok(path)
}

// ---------------------------------------------------------------------------------------------------------------------
// The seams: Fab (the jobs' records and the proof runs) and git (the lane's tip, read only).
// ---------------------------------------------------------------------------------------------------------------------

/// One proof run asked of Fab: the failing job's own command on the tip, alone or with the patch.
pub struct ProofAsk<'a> {
    pub repo: &'a Path,
    pub tip: &'a str,
    pub patch: Option<&'a Path>,
    /// Fab's idempotency key: the same ask after a restart is the same job.
    pub key: String,
    pub argv: &'a [String],
    /// When the red was seen, in epoch seconds: Fab ranks a job by how long somebody has waited for it (0: not said).
    pub since: i64,
    /// The reds alone: a small ask, which starts where a whole gate's would wait for room.
    pub small: bool,
    /// How long its answer is waited for; a job that is not through by then is stopped.
    pub wait: Duration,
}

/// What a proof run answered: its job id (empty when none was made), its exit (None: no verdict) and Fab's words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proved {
    pub job: String,
    pub exit: Option<i32>,
    pub said: String,
}

/// A commit whose build the landing engine is asked about: it is on no lane, and nothing of it lands.
pub struct TryAsk<'a> {
    /// The project's name at the landing engine, and the folder that has the commit.
    pub project: &'a str,
    pub from: &'a Path,
    pub commit: &'a str,
    /// The red's author, whose right to land there is asked.
    pub by: &'a str,
    pub wait: Duration,
}

/// A commit of the loop's own that is handed in on a lane of its own, in the name of the seat whose change it is.
pub struct EnterAsk<'a> {
    pub project: &'a str,
    pub from: &'a Path,
    pub commit: &'a str,
    pub branch: &'a str,
    /// Whose right to land there is asked, and whom the engine tells of what comes after.
    pub by: &'a str,
    pub wait: Duration,
}

/// The door's answer, and the seat that keeps the door: it reads what went in by itself.
#[derive(Clone, Debug, Default)]
pub struct Entered {
    pub landed: bool,
    pub lines: Vec<String>,
    pub reader: Option<String>,
}

/// Hands a commit in; Err is why there is no answer.
pub type Enter = std::sync::Arc<dyn Fn(&EnterAsk<'_>) -> Result<Entered, String> + Send + Sync>;

/// Asks the landing engine for a try; Err is why it has no answer.
pub type TryOut = std::sync::Arc<dyn Fn(&TryAsk<'_>) -> Result<fleetd_land::words::Tried, String> + Send + Sync>;

/// The Fab a cure reads and asks. [`FabCli`] is the real one; a test hands in its own.
pub trait Fab: Send + Sync {
    /// `fab job get JOB`: the job's record, None when it does not read.
    fn job(&self, job: &str) -> Option<Value>;
    /// `fab job log JOB`: the log fab keeps for it, None when it does not read.
    fn log(&self, job: &str) -> Option<String>;
    /// One proof job, waited on to its end.
    fn prove(&self, ask: &ProofAsk<'_>) -> Proved;
    /// Whether a commit builds on main, by a warm room of the landing engine. Err: no answer, and a job is asked.
    fn try_out(&self, _ask: &TryAsk<'_>) -> Result<fleetd_land::words::Tried, String> {
        Err("no landing engine is asked here".into())
    }
    /// Hands a commit in at the door, as its author does with fleet land enter.
    fn enter(&self, _ask: &EnterAsk<'_>) -> Result<Entered, String> {
        Err("no landing engine is asked here".into())
    }
}

/// The `fab` on PATH, the client every seat runs.
pub struct FabCli;

/// The same, and the landing engine beside it.
#[derive(Clone)]
pub struct WithEngine {
    pub try_out: TryOut,
    pub enter: Enter,
}

impl Fab for WithEngine {
    fn job(&self, job: &str) -> Option<Value> {
        FabCli.job(job)
    }
    fn log(&self, job: &str) -> Option<String> {
        FabCli.log(job)
    }
    fn prove(&self, ask: &ProofAsk<'_>) -> Proved {
        FabCli.prove(ask)
    }
    fn try_out(&self, ask: &TryAsk<'_>) -> Result<fleetd_land::words::Tried, String> {
        (self.try_out)(ask)
    }
    fn enter(&self, ask: &EnterAsk<'_>) -> Result<Entered, String> {
        (self.enter)(ask)
    }
}

/// The no of a red that somebody cured first.
pub const TOO_LATE: &str = "this red was over before this cure came to an end, so it came too late";
/// What a red's author is promised: from the first request, a patch or a no within this.
pub const ANSWER_S: u64 = 420;
/// How much longer a proof may run whose patch is written in time. Its author hears at the time he was given that
/// the patch is there and unproven, and hears the end.
pub const LATE_S: u64 = 600;
/// What of it is kept for the proof: of the last five, the slowest but one took 132 s.
const PROOF_S: u64 = 140;
/// The least a request is sent for.
const LOOK_S: u64 = 30;
const LAST_S: u64 = 90;
/// The last ask. The looks a cure has.
const LOOKS: usize = 2;
const NO_LOOK: &str = "\n\nNo look is left. From what you saw, answer now with the diff, or with NO: and the cause you found, naming the file and line.";
/// How long a proof may run, the same for each: the ask under one key must be one ask. With the minutes left in it
/// the second ask of a proof, after the front began anew or a red proof, was refused as another payload and a
/// written patch went unproven. Who waits no longer ends the job by hand.
const REDS_WALL_MIN: u64 = (ANSWER_S + LATE_S) / 60;

fn run_bounded(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> Result<fleetd_infra::child::Bounded, String> {
    if stdin.is_none() {
        cmd.stdin(Stdio::null());
    }
    fleetd_infra::child::capped(cmd, stdin, timeout, cap).map_err(|e| e.to_string())
}

/// The first `job_<24 hex>` word in a client's answer (`fab: id=job_...`).
pub fn job_id_in(text: &str) -> Option<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|w| w.len() == 28 && w.starts_with("job_") && w[4..].bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
}

fn is_terminal_job_state(state: &str) -> bool {
    matches!(state, "SUCCEEDED" | "FAILED" | "CANCELLED")
}

/// A job record's state and its terminal test exit: None while the job is still live (even when an earlier requeued attempt
/// carries an exit code), when it was cancelled, or when Fab classified its failure as infrastructure.
pub fn job_exit(job: &Value) -> (String, Option<i32>) {
    let state = job.get("state").and_then(Value::as_str).unwrap_or_default().to_owned();
    let raw = job
        .get("attempts")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .and_then(|a| a.get("exit_code"))
        .and_then(Value::as_i64)
        .or_else(|| job.get("exit_code").and_then(Value::as_i64))
        .map(|c| c as i32);
    let exit = match state.as_str() {
        "SUCCEEDED" => raw.filter(|&c| c == 0),
        "FAILED" if job.get("failure_class").and_then(Value::as_str) != Some("infra") => raw.filter(|&c| c != 0),
        _ => None,
    };
    (state, exit)
}

/// The longest log that is read.
const LOG_BYTES: usize = 64 << 20;

impl FabCli {
    /// A job's whole log through `fab`, or a stub in tests.
    pub fn log_with(&self, fab: &std::ffi::OsStr, job: &str) -> Option<String> {
        let got = run_bounded(Command::new(fab).args(["job", "log", job]), None, Duration::from_secs(120), LOG_BYTES).ok()?;
        got.ok().then(|| got.out_text())
    }

    fn job_with(&self, fab: &std::ffi::OsStr, job: &str) -> Option<Value> {
        let got = run_bounded(Command::new(fab).args(["job", "get", job]), None, Duration::from_secs(60), 4 << 20).ok()?;
        if !got.ok() {
            return None;
        }
        // The answer leads with a line of prose (its expected finish), then the record as JSON.
        let text = got.out_text();
        let at = if text.starts_with('{') { 0 } else { text.find("\n{")? + 1 };
        serde_json::from_str(&text[at..]).ok()
    }

    /// Runs one proof through `fab` (the `fab` binary on PATH in production, or a stub in tests).
    pub fn prove_with(&self, fab: &std::ffi::OsStr, ask: &ProofAsk<'_>) -> Proved {
        if ask.wait.is_zero() {
            return Proved { said: "its cure's time is over before the proof started".into(), ..Proved::default() };
        }
        let until = std::time::Instant::now() + ask.wait;
        let mut cmd = Command::new(fab);
        cmd.arg("test").arg("--repo").arg(ask.repo).args(["--ref", ask.tip, "--key", &ask.key, "--detach", "--compiler-use", "rust", "--wall-min", &REDS_WALL_MIN.to_string()]);
        cmd.args(asks_of(ask));
        if let Some(patch) = ask.patch {
            cmd.arg("--patch").arg(patch);
        }
        cmd.arg("--").args(ask.argv).current_dir(ask.repo);
        let submit_left = until.saturating_duration_since(std::time::Instant::now()).max(Duration::from_secs(1));
        let submitted = match run_bounded(&mut cmd, None, submit_left, 1 << 20) {
            Ok(got) => got,
            Err(e) => return Proved { said: format!("fab test did not start: {e}"), ..Proved::default() },
        };
        let text = format!("{}{}", submitted.out_text(), submitted.err_text());
        let Some(job) = job_id_in(&text) else {
            return Proved { said: format!("fab test answered no job: {}", last_line(&text)), ..Proved::default() };
        };
        // Followed to its end (`fab job wait`); the verdict is the record's own exit, not the client's.
        let wait_left = until.saturating_duration_since(std::time::Instant::now());
        if !wait_left.is_zero() {
            let _ = run_bounded(Command::new(fab).args(["job", "wait", &job]), None, wait_left, 1 << 20);
        }
        let cancel = |job: &str| {
            let _ = run_bounded(Command::new(fab).args(["job", "cancel", job, "--reason", "its cure's time is over"]), None, Duration::from_secs(20), 1 << 20);
        };
        match self.job_with(fab, &job) {
            Some(rec) => {
                let (state, exit) = job_exit(&rec);
                if !is_terminal_job_state(&state) {
                    cancel(&job);
                }
                Proved { job, exit, said: state }
            }
            None => {
                cancel(&job);
                Proved { job, exit: None, said: "its record did not read after the wait".into() }
            }
        }
    }
}

impl Fab for FabCli {
    fn job(&self, job: &str) -> Option<Value> {
        self.job_with(std::ffi::OsStr::new("fab"), job)
    }

    fn log(&self, job: &str) -> Option<String> {
        // The landing engine names the file that holds a test's output; one that is on another box does not read here.
        if Path::new(job).is_absolute() {
            return fleetd_infra::fs::read_regular(Path::new(job)).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
        }
        self.log_with(std::ffi::OsStr::new("fab"), job)
    }

    fn prove(&self, ask: &ProofAsk<'_>) -> Proved {
        self.prove_with(std::ffi::OsStr::new("fab"), ask)
    }
}

/// What a proof asks of Fab beyond its command. One tip waits for it since its red was seen; that ranks it in its
/// own class, never before a land.
fn asks_of(ask: &ProofAsk<'_>) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    if ask.small {
        words.extend(["--cores", "1:6", "--memory-gb", "7"].map(str::to_owned));
    }
    if ask.since > 0 {
        words.extend(["--serves".to_owned(), format!("blocks=1@{}", ask.since)]);
    }
    words
}

pub(crate) fn text_at(repo: &Path, tip: &str, path: &str) -> Option<String> {
    git(repo, &["show", &format!("{tip}:{path}")], &[]).ok() // fail-open-allow: a file the patch makes has no text before it
}

/// The commit a cure's patch stands on: the engine's judged merge when it is in `repo`, else the lane's tip.
pub(crate) fn cured_at<'a>(repo: &Path, red: &'a LandRed) -> &'a str {
    let judged = !red.there && red.judged.len() == 40 && red.judged.chars().all(|c| c.is_ascii_hexdigit());
    if judged && git(repo, &["cat-file", "-e", &format!("{}^{{commit}}", red.judged)], &[]).is_ok() {
        return &red.judged;
    }
    &red.tip
}

/// The seat a commit's own `Fleet-Seat` line names, or "".
pub(crate) fn seat_of(repo: &Path, sha: &str, entered_by: &str) -> String {
    // fail-open-allow: a commit that names no seat has nobody to tell, and the cure's record says so.
    let said = git(repo, &["log", "-1", "--format=%an%n%(trailers:key=Fleet-Seat,valueonly)", sha, "--"], &[]).unwrap_or_default();
    let mut lines = said.lines().map(str::trim);
    // Who entered it by the landing engine, when the commit names no seat: a push past the engine stands there under git's name.
    let person = lines.next().unwrap_or_default();
    match lines.next().filter(|l| !l.is_empty()) {
        Some(seat) => seat.to_owned(),
        None if entered_by != person => entered_by.to_owned(),
        None => String::new(),
    }
}

fn last_line(text: &str) -> String {
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("nothing").trim().chars().take(300).collect()
}

/// git in `repo`, its files and names left alone, with no global config (the fleet's rule), bounded.
pub(crate) fn git(repo: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let got = run_bounded(&mut cmd, None, Duration::from_secs(60), 8 << 20)?;
    if got.ok() {
        Ok(got.out_text())
    } else {
        Err(format!("git {} exited {}: {}", args.first().unwrap_or(&""), got.code().unwrap_or(-1), last_line(&got.err_text())))
    }
}


/// About five thousand tokens at the 3.2 characters a token the first live cures measured.
const CONTEXT_CHARS: usize = 15_000;
const FAILURE_CHARS: usize = 4000;
const OTHER_CHARS: usize = 500;
/// The least room the lane's diff gets, however long the rest is; it takes all that CONTEXT_CHARS leaves.
const DIFF_CHARS: usize = 3500;
const WINDOWS_CHARS: usize = 4000;
const TEST_CHARS: usize = 3000;
/// What the names of the reds get in the request, and how many of them are asked for their file: one change that
/// kept the front from starting made 644 tests red.
const IDS_CHARS: usize = 2400;
const IDS_READ: usize = 40;
const WINDOW_LINES: usize = 25;
/// What a red of the compiler gets for all its places: about 6,500 tokens.
const ERRORS_CHARS: usize = 24_000;
/// The most files shown a window of, each its share of WINDOWS_CHARS.
const WINDOWS: usize = 4;

pub(crate) fn cap(text: &str, n: usize) -> String {
    if text.len() <= n {
        return text.to_owned();
    }
    let mut end = n;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... cut at {n} chars]", &text[..end])
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
}

/// The files (and lines) the red ids name, resolved against the tip: a lane-changed file first, then any file the
/// tip holds; then those the red's own message `said` names, its panic's file and line first. A clippy id or a panic names
/// a path relative to `rust/` or under a node's build root; a ledger id trails its row key. A runner file every crate has
/// is no file of the red's unless a line in it is named; a lib test's id names its crate, whose file for the id's module is
/// taken last.
pub fn named_paths(ids: &[String], said: &str, changed: &[String], at_tip: &dyn Fn(&str) -> bool) -> Vec<(String, Option<usize>)> {
    let mut out: Vec<(String, Option<usize>)> = Vec::new();
    // A word of the message that reads as a file: it holds a folder and its last name an extension.
    let words = said
        .split_whitespace()
        .map(|w| w.trim_start_matches(|c: char| !is_path_char(c)).trim_end_matches(['.', ',', ';']))
        .filter(|w| w.split(':').next().is_some_and(|p| p.rsplit_once('/').is_some_and(|(_, name)| name.contains('.'))))
        .take(24);
    // `fleetd_seats:src/lib.rs::duty::...` is crate fleetd-seats.
    let crate_dir = |id: &str| {
        let name = id.split(':').next().filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))?;
        let dir = format!("rust/crates/{}", name.replace('_', "-"));
        at_tip(&format!("{dir}/Cargo.toml")).then_some(dir)
    };
    let mut modules = Vec::new();
    for (k, id) in ids.iter().map(String::as_str).chain(words).enumerate() {
        let parts: Vec<&str> = id.split(':').collect();
        let own = if k < ids.len() { crate_dir(id) } else { None };
        if let (Some(dir), Some((_, name))) = (&own, id.split_once("::")) {
            let mods: Vec<&str> = name.split("::").collect();
            let held = (1..mods.len()).rev().map(|n| mods[..n].join("/")).find_map(|m| {
                [format!("{dir}/src/{m}.rs"), format!("{dir}/src/{m}/mod.rs")].into_iter().find(|p| at_tip(p))
            });
            modules.extend(held.map(|p| (p, None)));
        }
        for (i, part) in parts.iter().enumerate() {
            let word: String = part.chars().take_while(|c| is_path_char(*c)).collect();
            if !(word.contains('/') || word.contains('.')) {
                continue;
            }
            let word = match word.find("rust/crates/") {
                Some(k) => word[k..].to_owned(),
                None => word.trim_start_matches('/').to_owned(),
            };
            // A key glued to a file (ledger/divergences.jsonl_'row'): cut back to the end of the last extension.
            let mut tries = vec![word.clone()];
            if let Some(dot) = word.rfind('.') {
                if let Some(e) = word[dot + 1..].find(|c: char| !c.is_ascii_alphanumeric()) {
                    tries.push(word[..dot + 1 + e].to_owned());
                }
            }
            let line = parts.get(i + 1).and_then(|n| n.trim().parse::<usize>().ok());
            if line.is_none() && shared_file(word.rsplit('/').next().unwrap_or_default()) {
                continue;
            }
            let found = tries.iter().find_map(|t| {
                own.as_ref()
                    .map(|dir| format!("{dir}/{t}"))
                    .filter(|p| at_tip(p))
                    .or_else(|| changed.iter().find(|c| *c == t || c.ends_with(&format!("/{t}"))).cloned())
                    .or_else(|| at_tip(t).then(|| t.clone()))
                    .or_else(|| {
                        let r = format!("rust/{t}");
                        at_tip(&r).then_some(r)
                    })
            });
            if let Some(path) = found {
                if !out.iter().any(|(p, l)| *p == path && *l == line) {
                    out.push((path, line));
                }
            }
        }
    }
    for held in modules {
        if !out.iter().any(|(p, _)| *p == held.0) {
            out.push(held);
        }
    }
    out
}

/// The lane's changed files, the likeliest cause of the red first: the files it names, then the first one's folder, its
/// crate, the crates that crate depends on (`manifest` is its Cargo.toml), the rest; a test after every source.
fn nearest(changed: &[String], named: &[String], manifest: &str) -> Vec<String> {
    let crate_of = |p: &str| p.strip_prefix("rust/crates/").and_then(|r| r.split('/').next()).map(str::to_owned);
    let first = named.first().map(String::as_str).unwrap_or_default();
    let folder = first.rsplit_once('/').map(|(dir, _)| format!("{dir}/")).unwrap_or_default();
    let mut out = changed.to_vec();
    out.sort_by_key(|p| {
        let of = crate_of(p);
        let far = if named.contains(p) {
            0
        } else if !folder.is_empty() && p.starts_with(&folder) {
            1
        } else if of.is_some() && of == crate_of(first) {
            2
        } else if of.is_some_and(|c| manifest.lines().any(|l| l.split([' ', '=', '.']).next() == Some(c.as_str()))) {
            3
        } else {
            4
        };
        (is_test_path(p), far)
    });
    out
}

/// The lane's diff in `files`, whole file by file while it fits `most`, no file over half of it; then the names of
/// those cut or left out, so the model knows what it has not read.
fn lane_diff(repo: &Path, from: &str, tip: &str, files: &[String], most: usize) -> String {
    let (mut out, mut unread) = (String::new(), Vec::new());
    for path in files {
        let left = most.saturating_sub(out.len()).min(most / 2);
        let diff = if left < 400 { String::new() } else { git(repo, &["diff", "-U3", from, tip, "--", path], &[]).unwrap_or_default() };
        if diff.is_empty() || diff.len() > left {
            unread.push(path.as_str());
        }
        if !diff.is_empty() {
            out.push_str(&cap(&diff, left));
            out.push('\n');
        }
    }
    if !unread.is_empty() {
        out.push_str(&format!("Changed files not shown, or cut above: {}\n", cap(&unread.join(", "), 1200)));
    }
    out
}

/// A line that says something passed: never a failure, whoever printed it.
fn passing(line: &str) -> bool {
    let t = line.trim();
    t.ends_with("... ok") || ["ok ", "ok\t", "PASS", "test result: ok"].iter().any(|p| t.starts_with(p))
}

/// A crate's one test binary or a module root: a name every crate has, so it names no red and no file.
fn shared_file(name: &str) -> bool {
    matches!(name, "mod.rs" | "lib.rs" | "main.rs") || (name.starts_with("suite") && name.ends_with(".rs"))
}

/// A compile error on one line, as the landing engine asks for it: `FILE:LINE:COLUMN: error[E0063]: ...`.
fn short_error(line: &str) -> bool {
    line.split_once(": error").is_some_and(|(at, said)| at.contains(".rs:") && !at.contains(' ') && said.starts_with(['[', ':']))
}

/// One failure in a gate's log: how much it says of the red (0 the red itself, 1 another failure's own message, 2 a panic
/// no test's block holds, 3 a line that only says something failed) and its text.
struct Failure {
    rank: u8,
    text: String,
}

/// Each Go test that failed, with what it said: that stands between its RUN line and the line that says it failed,
/// and the landing engine sets "| " before each line of a batch.
fn go_failures(lines: &[&str], tests: &[&str]) -> Vec<Failure> {
    let bare = |l: &str| l.strip_prefix("| ").unwrap_or(l).to_owned();
    let failed: Vec<(usize, String)> = lines.iter().enumerate().filter_map(|(k, l)| Some((k, bare(l).strip_prefix("--- FAIL: ")?.split(' ').next()?.to_owned()))).collect();
    let red = |name: &str| tests.contains(&name);
    let mut out = Vec::new();
    for (k, test) in &failed {
        // The parts of a red test are told with it.
        if test.match_indices('/').any(|(at, _)| red(&test[..at])) {
            continue;
        }
        let begins = |l: &str| bare(l).strip_prefix("=== RUN").is_some_and(|l| l.trim() == test);
        let from = lines[..*k].iter().rposition(|l| begins(l)).unwrap_or(k.saturating_sub(12)) + 1;
        let to = (k + 1..lines.len()).find(|&n| !bare(lines[n]).starts_with(' ')).unwrap_or(lines.len());
        let said = || lines[from..*k].iter().chain(&lines[k + 1..to]).map(|l| bare(l)).filter(|l| !l.trim().is_empty() && !l.starts_with("=== ") && !l.trim_start().starts_with("--- PASS"));
        // What a test says by its own hand is set in; the rest is what it printed.
        let own: Vec<String> = said().filter(|l| l.starts_with("    ")).collect();
        let said = if own.is_empty() { said().collect() } else { own }.join("\n");
        // A Go test says the first fault first, a script of another language its cause at the end.
        let said = if test.contains('/') { said[(said.len().saturating_sub(2000)..=said.len()).find(|&i| said.is_char_boundary(i)).unwrap_or(0)..].to_owned() } else { cap(&said, 2000) };
        out.push(Failure { rank: u8::from(!red(test)), text: format!("{}\n{said}", bare(lines[*k])) });
    }
    out
}

/// Where a test stands: libtest and Go ids name it last.
fn test_place(repo: &Path, tip: &str, id: &str) -> Option<(String, usize)> {
    let name = id.rsplit("::").next().filter(|n| n.len() >= 3 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))?;
    // fail-open-allow: a test that is not found is not shown
    let hits = git(repo, &["grep", "-n", "-E", &format!("(fn|func) {name}\\b"), tip, "--", "*.rs", "*.go"], &[]).ok()?;
    // <tip>:<path>:<line>:<text>
    let mut f = hits.lines().next()?.splitn(4, ':').skip(1);
    Some((f.next()?.to_owned(), f.next()?.parse().ok()?))
}

/// What the log says failed, the red's own message first. A failure is a test's `---- <name> stdout ----` block from
/// just before its panic, a check's or a gate's FAIL line with its findings, a panic outside a block, a compile error, or
/// a bare FAILED line; it is the red's own when it names the test, the file (never a runner every crate has) or the
/// check the red id names. A passing line is in none.
fn failures(log: &str, ids: &[String]) -> Vec<Failure> {
    let lines: Vec<&str> = log.lines().collect();
    // Letters, digits and _ only, so a staging id's joined words meet the words its FAIL line prints.
    let plain = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect::<String>();
    let tests: Vec<&str> = ids.iter().filter_map(|id| id.split_once("::").map(|(_, name)| name)).collect();
    let needles: Vec<String> = ids
        .iter()
        .flat_map(|id| {
            let last = id.rsplit("::").next().unwrap_or(id).rsplit('/').next().unwrap_or(id);
            let file = id.split(':').filter_map(|p| p.rsplit('/').next()).find(|f| f.contains('.') && !shared_file(f));
            [(!id.contains("::") || id.starts_with("suite:")).then_some(last), file].into_iter().flatten().map(plain).collect::<Vec<_>>()
        })
        .filter(|n| n.len() >= 6 && !n.starts_with("part_"))
        .collect();
    let block = |l: &str| l.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")).map(str::to_owned);
    let starts = |l: &str| -> Option<u8> {
        let t = l.trim_start();
        if passing(l) {
            None
        } else if block(l).is_some() || t.starts_with("FAIL ") {
            Some(1)
        } else if l.contains("panicked at") {
            Some(2)
        } else if short_error(l) {
            Some(1)
        } else if ["error: test failed", "error: could not compile"].iter().any(|p| t.starts_with(p)) || l.contains("FAILED") || l.ends_with(" failed:") {
            Some(3)
        } else {
            (l.starts_with("error[") || l.starts_with("error:")).then_some(1)
        }
    };
    let mut out = go_failures(&lines, &tests);
    // The landing engine's runs print a failed test's beginning apart from the output's end, so one test can stand there twice.
    let mut told: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(mut rank) = starts(lines[i]) else {
            i += 1;
            continue;
        };
        let name = block(lines[i]);
        // A block runs to the next one or the runner's own list; any other failure to the next, or twelve lines on.
        let most = if name.is_some() { lines.len() } else { (i + if rank == 3 || short_error(lines[i]) { 1 } else { 12 }).min(lines.len()) };
        let end = (i + 1..most)
            .find(|&k| match name {
                Some(_) => lines[k] == "failures:" || block(lines[k]).is_some(),
                None => starts(lines[k]).is_some(),
            })
            .unwrap_or(most);
        let panic = (i..end).find(|&k| lines[k].contains("panicked at"));
        if let Some(name) = name.as_ref().filter(|_| panic.is_some()) {
            if told.contains(name) {
                i = end;
                continue;
            }
            told.push(name.clone());
        }
        let mut kept = vec![lines[i]];
        // What the test printed before its panic is worth its last lines, not its first.
        let from = panic.filter(|_| name.is_some()).map_or(i + 1, |p| p.saturating_sub(4).max(i + 1));
        kept.extend(lines[from..end].iter().copied().filter(|l| !passing(l) && !l.trim().is_empty()).take(40));
        let own = match &name {
            Some(name) => tests.iter().any(|t| t == name),
            None => rank < 3 && kept.iter().any(|l| needles.iter().any(|n| plain(l).contains(n.as_str()))),
        };
        if own {
            rank = 0;
        }
        out.push(Failure { rank, text: kept.join("\n") });
        i = end;
    }
    out.sort_by_key(|f| f.rank);
    out
}

/// The failing job's failures as the model reads them ([`failures`]), the red's own first and each within its share, so
/// no later failure and no long one pushes the red's message out; the log's end when none reads.
fn shown(found: &[Failure], log: &str) -> String {
    if found.is_empty() {
        let start = log.len().saturating_sub(3000);
        let start = (start..log.len()).find(|i| log.is_char_boundary(*i)).unwrap_or(log.len());
        return log[start..].lines().filter(|l| !passing(l) && !l.starts_with("fabd-node: ")).collect::<Vec<_>>().join("\n");
    }
    let own = found.iter().filter(|f| f.rank == 0).count().max(1);
    let each = (FAILURE_CHARS / own).clamp(600, 2000);
    // Beside the red's own message another one is a hint: a sister test at times says the cause in words, but it is not what is asked.
    let room = |f: &Failure| if f.rank > 0 && found[0].rank == 0 { OTHER_CHARS } else { each };
    cap(&found.iter().map(|f| cap(&f.text, room(f))).collect::<Vec<_>>().join("\n...\n"), FAILURE_CHARS)
}

/// The red's own message; with no red itemized, the failure that says the most.
fn message(found: &[Failure], log: Option<&str>) -> String {
    let said: Vec<&str> = found.iter().filter(|f| f.rank == found[0].rank && f.rank < 3).take(3).map(|f| f.text.as_str()).collect();
    // A script's own runner prints its message before the line that says it failed: then the end of the log is the message.
    if let Some(log) = log.filter(|_| found.iter().all(|f| f.rank == 3)) { format!("{}\n{}", said.join("\n"), shown(&[], log)) } else { said.join("\n") }
}

const ERRORS_DIFF_CHARS: usize = 8000;

/// Every place the compiler names, by file, each with the lines a cure there needs: more above, where the thing is bound, than
/// below. Narrowed until all of them fit in `most`. Empty when the compiler named none.
fn error_places(log: &str, most: usize, read: &dyn Fn(&str) -> Option<String>) -> String {
    let mut files: Vec<(String, Vec<usize>)> = Vec::new();
    for l in log.lines().filter(|l| short_error(l)) {
        let mut at = l.split(':');
        let (Some(path), Some(line)) = (at.next(), at.next().and_then(|n| n.parse::<usize>().ok())) else { continue };
        let path = if path.starts_with("rust/") { path.to_owned() } else { format!("rust/{path}") };
        match files.iter_mut().find(|(p, _)| *p == path) {
            Some((_, lines)) => lines.push(line),
            None => files.push((path, vec![line])),
        }
    }
    let texts: Vec<(String, Vec<usize>, String)> = files.into_iter().filter_map(|(p, lines)| read(&p).map(|t| (p, lines, t))).collect();
    let mut out = String::new();
    for (above, below) in [(14, 4), (14, 1), (8, 1), (3, 1), (0, 0)] {
        out.clear();
        for (path, lines, text) in &texts {
            out.push_str(&format!("--- {path} at the tip, errors at {} ---\n", lines.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")));
            let mut before = false;
            for (k, line) in text.lines().enumerate().map(|(k, l)| (k + 1, l)) {
                let near = lines.iter().any(|&e| k + above >= e && k <= e + below);
                if near {
                    out.push_str(&format!("{k}: {line}\n"));
                } else if before {
                    out.push_str("...\n");
                }
                before = near;
            }
        }
        if out.len() <= most {
            break;
        }
    }
    cap(&out, most)
}

/// The structs a compile error says a field is missing in and the functions it says are called with too few or too many arguments,
/// each where it is declared: a cure there needs the type.
fn declared(log: &str, find: &dyn Fn(&str) -> String, read: &dyn Fn(&str) -> Option<String>) -> String {
    let mut names: Vec<String> = Vec::new();
    for l in log.lines().filter(|l| short_error(l)) {
        let name = l.split_once("in initializer of `").and_then(|(_, n)| n.split('`').next()).and_then(|n| n.rsplit("::").next()).and_then(|n| n.split('<').next());
        let named = name.map(|n| format!("struct {n}")).or_else(|| {
            // The compiler points at the call's first letter and names no function.
            let mut at = l.split(':');
            let (path, line, column) = (at.next()?, at.next()?.parse::<usize>().ok()?, at.next()?.parse::<usize>().ok()?);
            let path = if path.starts_with("rust/") { path.to_owned() } else { format!("rust/{path}") };
            let text = l.contains("error[E0061]").then(|| read(&path)).flatten()?;
            let call: String = text.lines().nth(line.checked_sub(1)?)?.chars().skip(column.checked_sub(1)?).take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':')).collect();
            call.rsplit("::").next().filter(|n| !n.is_empty()).map(|n| format!("fn {n}"))
        });
        names.extend(named.filter(|n| !names.contains(n)));
    }
    let mut out = String::new();
    for name in names.into_iter().take(3) {
        let hits = find(&format!("{name}\\b"));
        let mut at = hits.lines().next().unwrap_or_default().splitn(4, ':').skip(1);
        let (Some(path), Some(line)) = (at.next(), at.next().and_then(|n| n.parse::<usize>().ok())) else { continue };
        if let Some(text) = read(path) {
            out.push_str(&format!("--- {name}, {path} at the tip ---\n{}\n", window(&text, Some(line + 8), 9)));
        }
    }
    out
}

/// The names a red's message holds that a search finds again: words of small letters with a _ in them.
fn names_in(said: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in said.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if w.len() > 5 && w.trim_matches('_').contains('_') && w.starts_with(|c: char| c.is_ascii_lowercase()) && !w.contains(|c: char| c.is_ascii_uppercase()) && !out.iter().any(|o| o == w) {
            out.push(w.to_owned());
        }
    }
    out.truncate(12);
    out
}

/// [`window`] narrowed until it fits in `most` characters, so the named line stays in it.
fn window_in(text: &str, line: Option<usize>, mut around: usize, most: usize) -> String {
    loop {
        let w = window(text, line, around);
        if w.len() <= most || around < 3 {
            return cap(&w, most);
        }
        around -= 2;
    }
}

/// The window of one file at the tip around a line (the first lines when none is named), numbered as the file is.
fn window(text: &str, line: Option<usize>, around: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let at = line.unwrap_or(1).max(1) - 1;
    let from = at.saturating_sub(around);
    let to = at.saturating_add(around).saturating_add(1).min(lines.len());
    (from..to).map(|k| format!("{}: {}", k + 1, lines[k])).collect::<Vec<_>>().join("\n")
}

/// What the context was built from, kept on the record so a reader sees what the model read.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub prompt: String,
    pub merge_base: String,
    pub files: Vec<String>,
    /// Every file the lane changed.
    pub changed: Vec<String>,
    /// The same, the likeliest cause of the red first.
    pub near: Vec<String>,
    /// The places the reds name, as looks.
    pub places: Vec<String>,
    /// The compiler named many places ([`MANY_ERRORS`]).
    pub many: bool,
    /// The names the red's message holds ([`names_in`]).
    pub names: Vec<String>,
    pub log_read: bool,
}

/// The cure's system words: the two forms an answer may take and what no answer may do.
pub const SYSTEM: &str = "You cure one red land attempt in a git repository. Decide the smallest change to the lane's tip \
that makes the named reds pass for the right reason. Answer in exactly one of three forms. \
1) A unified diff against the tip in one fenced block that starts with three backticks and the word diff, with a/ and b/ \
paths and hunk headers git apply accepts, then one line saying why. \
2) A look at the repository at the tip: one line need_files: [\"path\", \"path:120-260\", \"grep:words@folder\"] with at most \
four looks (a file, a range of its lines, or the lines git grep finds for a basic regular expression), and you are asked again with what they show. \
Look as often as the cure needs: never answer NO because something was not shown, look at it. Copy the diff's context lines \
from what was shown, without the line numbers. \
3) A line starting NO: and the reason, when the cure is not a change to the lane (an infrastructure fault, a timing or \
load flake, a red that belongs to main or that the lane's diff did not cause). \
Never weaken, skip or delete a test or an assertion, never add a lint allowance, and never edit a check, its \
allow-list or its baseline to silence it. Leave Cargo.lock out of a diff that changes a Cargo.toml: cargo writes it. A Fab job reruns the reds on the tip plus your patch, \
and only a green run is offered.";

/// The form of an answer that asks for a look: the last ask does not offer it.
const LOOK_FORM: &str = "2) A look at the repository at the tip: one line need_files: [\"path\", \"path:120-260\", \"grep:words@folder\"] with at most \
four looks (a file, a range of its lines, or the lines git grep finds for a basic regular expression), and you are asked again with what they show. \
Look as often as the cure needs: never answer NO because something was not shown, look at it. ";

/// The system words of an ask.
fn system(last: bool, by_edits: bool) -> String {
    let form = SYSTEM.find("1) ").zip(SYSTEM.find("2) ")).map(|(a, b)| &SYSTEM[a..b]).filter(|_| by_edits).unwrap_or_default();
    let copy = "Copy the diff's context lines from what was shown, without the line numbers. ";
    let said = if form.is_empty() { SYSTEM.to_owned() } else { SYSTEM.replace(copy, "").replace(form, crate::cure_edits::FORM) };
    if last { said.replace(LOOK_FORM, "").replace("one of three forms", "one of two forms").replace("3) A line", "2) A line") } else { said }
}

/// Build the request's prompt for one red (2 to 5 thousand tokens): the red, the failing job's failure lines, the
/// lane's diff nearest the red first, the files the red names around the named lines, and the red test's source.
pub fn build_context(red: &LandRed, repo: &Path, log: Option<&str>) -> Context {
    let mut ctx = Context::default();
    // Where the change that brought the red is known, main before it: its last green can be unknown, or many changes back.
    let before = Some(&red.guilty).filter(|g| !g.is_empty()).and_then(|g| git(repo, &["rev-parse", "--verify", &format!("{g}^1")], &[]).ok());
    let base = before.as_deref().map(str::trim).unwrap_or(if red.base.is_empty() { "origin/main" } else { &red.base });
    let mb = git(repo, &["merge-base", base, &red.tip], &[]).map(|s| s.trim().to_owned()).unwrap_or_default();
    ctx.merge_base = mb.clone();
    let changed: Vec<String> = if mb.is_empty() {
        Vec::new()
    } else {
        git(repo, &["diff", "--name-only", &mb, &red.tip], &[]).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
    };
    let at_tip = |p: &str| git(repo, &["cat-file", "-e", &format!("{}:{p}", red.tip)], &[]).is_ok();
    let found = log.map(|l| failures(l, &red.ids)).unwrap_or_default();
    // A part that does not compile is a folder; its files are named by the compiler.
    // A script's suite is named by its path.
    let ids: Vec<String> = red.ids.iter().filter(|i| !i.starts_with("types:")).take(IDS_READ).map(|i| i.split_once("::TestSuites/").map_or(i.as_str(), |(_, path)| path).to_owned()).collect();
    let said = message(&found, log);
    let mut named = named_paths(&ids, &said, &changed, &at_tip);
    ctx.names = names_in(&said);
    let sources: Vec<(&String, (String, usize))> = red.ids.iter().filter(|i| i.contains("::")).take(3).filter_map(|id| Some((id, test_place(repo, &red.tip, id)?))).collect();
    // Go names the line that failed by its file alone, which stands beside its test.
    for (_, (path, _)) in sources.iter().filter(|(_, (path, _))| path.ends_with(".go")) {
        let file = format!("{}:", path.rsplit('/').next().unwrap_or(path));
        let line = said.split(&file).nth(1).and_then(|l| l.split(':').next()?.parse::<usize>().ok());
        if line.is_some() && !named.iter().any(|(p, l)| p == path && *l == line) {
            named.push((path.clone(), line));
        }
    }
    // Beside a script's test stand the files it walks: the first line there with a name of the message is where the red is.
    if let Some((test, folder)) = red.ids.iter().find_map(|i| i.split_once("::TestSuites/")).and_then(|(_, test)| Some((test, test.rsplit_once('/')?.0))) {
        for name in &ctx.names {
            let hits = git(repo, &["grep", "-n", "-I", "-w", "-e", name, &red.tip, "--", folder], &[]).unwrap_or_default();
            for (path, line) in hits.lines().filter_map(|l| { let mut f = l.splitn(4, ':').skip(1); Some((f.next()?, f.next()?.parse::<usize>().ok()?)) }) {
                if path != test && !path.ends_with(".md") && !named.iter().any(|(p, _)| p == path) {
                    named.push((path.to_owned(), Some(line)));
                }
            }
        }
    }
    ctx.files = named.iter().map(|(p, _)| p.clone()).collect();
    ctx.changed = changed.clone();
    ctx.places = named.iter().take(WINDOWS).map(|(p, line)| line.map_or_else(|| p.clone(), |l| format!("{p}:{l}"))).collect();
    ctx.log_read = log.is_some();
    let unknown = |s: &str| if s.is_empty() { "unknown".to_owned() } else { s.to_owned() };

    let mut p = if red.lane.starts_with(crate::resident::MAIN) {
        let since = if mb.is_empty() { String::new() } else { git(repo, &["log", "--first-parent", "--format=%h %an: %s", &format!("{mb}..{}", red.tip)], &[]).unwrap_or_default() };
        format!(
            "A test is red on main itself, and it is a true red: it was asked again alone and stayed red, and {}. The lane here is main, so \"it belongs to main\" is no reason for a NO: cure it on main as it is.\n\
             The test: {}\nFirst red at {}, last green at {}. The changes between:\n{}\n",
            if crate::resident::early(red) { "no change is named for it yet: most likely one of those below brought it, one that touches what the failure names".to_owned() } else if red.guilty.is_empty() { "no single change was found guilty of it".to_owned() } else { format!("commit {} brought it: without that one the test passes", red.guilty) },
            cap(&red.ids.join(", "), IDS_CHARS), red.tip, unknown(&red.base), cap(&since, 1500),
        )
    } else { format!(
        "A change was refused, or taken out of main again, for a red. Lane {}, tip {}, author {}, main as judged {}, the lane's merge-base with it {}.\n\
         What was red: {}\n\n",
        red.lane,
        red.tip,
        unknown(&red.seat),
        unknown(&red.base),
        unknown(&mb),
        cap(&red.ids.join(", "), IDS_CHARS),
    ) };
    match log {
        Some(log) => p.push_str(&format!("The failing run {}'s failure lines:\n{}\n\n", red.job, shown(&found, log))),
        None => p.push_str(&format!("The failing run {}'s log did not read.\n\n", red.job)),
    }
    // The red test's own source: a libtest or go id names the test last (`target:file::mod::name`, `go:pkg::TestName`).
    let mut tests = String::new();
    for (id, (path, line)) in &sources {
        if let Ok(text) = git(repo, &["show", &format!("{}:{path}", red.tip)], &[]) {
            let name = id.rsplit("::").next().unwrap_or_default();
            tests.push_str(&format!("--- the red test {name}, {path} at the tip ---\n{}\n", window(&text, Some(line + 28), 32)));
        }
    }
    let tests = cap(&tests, TEST_CHARS);
    let mut windows = String::new();
    // A line the red test's source already shows needs no window of its own.
    let apart: Vec<&(String, Option<usize>)> = named
        .iter()
        .filter(|(path, line)| !line.is_some_and(|l| tests.contains(&format!(", {path} at the tip")) && tests.contains(&format!("\n{l}: "))))
        .take(WINDOWS)
        .collect();
    let share = WINDOWS_CHARS / apart.len().max(1) - 160;
    for (path, line) in &apart {
        if let Ok(text) = git(repo, &["show", &format!("{}:{path}", red.tip)], &[]) {
            // With no line named, the one that names another of these files (an include, a fixture's reader), else the top.
            let others: Vec<&str> = named.iter().filter(|(p, _)| p != path).filter_map(|(p, _)| p.rsplit('/').next()).collect();
            let line = line.or_else(|| text.lines().position(|l| others.iter().any(|o| l.contains(o))).map(|k| k + 1));
            let at = line.map(|l| format!(", around line {l}")).unwrap_or_default();
            windows.push_str(&format!("--- {path} at the tip{at} ---\n{}\n", window_in(&text, line, WINDOW_LINES, share)));
        }
    }
    let windows = cap(&windows, WINDOWS_CHARS);
    // A red of the compiler shows every place it names, not the first four files.
    let read = |p: &str| git(repo, &["show", &format!("{}:{p}", red.tip)], &[]).ok();
    let places = if red.ids.iter().any(|i| i.starts_with("types:")) { error_places(log.unwrap_or_default(), ERRORS_CHARS, &read) } else { String::new() };
    let windows = if places.is_empty() { windows } else { places + &declared(log.unwrap_or_default(), &|w| grep_at(repo, &red.tip, w, "rust/crates"), &read) };
    let least = if log.unwrap_or_default().lines().filter(|l| short_error(l)).count() >= MANY_ERRORS { ctx.many = true; ERRORS_DIFF_CHARS } else { DIFF_CHARS };
    if !mb.is_empty() {
        let stat = git(repo, &["diff", "--stat=160", &mb, &red.tip], &[]).unwrap_or_default();
        p.push_str(&format!("The lane's diff, by file:\n{}\n", cap(&stat, 1000)));
        let near = ctx.files.first().and_then(|f| f.strip_prefix("rust/crates/")).and_then(|r| r.split('/').next());
        let manifest = near.and_then(|c| git(repo, &["show", &format!("{}:rust/crates/{c}/Cargo.toml", red.tip)], &[]).ok());
        let files = nearest(&changed, &ctx.files, &manifest.unwrap_or_default());
        ctx.near = files.clone();
        let room = CONTEXT_CHARS.saturating_sub(SYSTEM.len() + p.len() + tests.len() + windows.len()).max(least);
        p.push_str(&format!("The lane's diff, nearest the red first:\n{}\n", lane_diff(repo, &mb, &red.tip, &files, room)));
    }
    if !windows.is_empty() {
        p.push_str(&format!("The files the reds name:\n{windows}\n"));
    }
    if !tests.is_empty() {
        p.push_str(&format!("The red test's source:\n{tests}\n"));
    }
    p.push_str("Answer with the diff or with NO: and the reason.");
    ctx.prompt = p;
    ctx
}

// ---------------------------------------------------------------------------------------------------------------------
// The answer: its form, and whether it may be offered at all.
// ---------------------------------------------------------------------------------------------------------------------

/// The two forms an answer may take, or neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Patch(String),
    /// The reason, and the files its `need_files:` line asks to read.
    No(String, Vec<String>),
    Neither(String),
}

const FENCE: &str = "```";

/// The looks of an answer's `need_files: ["path", "grep:words", ...]` line, none when it has none or it is no such list.
/// A grep's own brackets and backslashes stay in it, a backslash JSON does not know read as itself.
fn need_files(text: &str) -> Vec<String> {
    // A look may come as a fence named need_files or with no brackets: one look a line, or parted by commas.
    if let Some(rest) = text.split_once(&format!("{FENCE}need_files")).map(|(_, r)| r.trim_start_matches(':').trim_start()).filter(|r| !r.starts_with('[')) {
        let body = rest.split(FENCE).next().unwrap_or_default();
        return body.lines().flat_map(|l| l.split(", ")).map(|l| l.trim().trim_matches(['"', ',', '`'])).filter(|l| !l.is_empty()).map(str::to_owned).collect();
    }
    let Some(list) = text.split_once("need_files").map(|(_, rest)| rest.trim_start_matches(':').trim_start()).filter(|r| r.starts_with('[')) else {
        let words = text.lines().find_map(|l| l.trim_start().strip_prefix("need_files:")).unwrap_or_default();
        return words.split_whitespace().map(|w| w.trim_matches(['"', ',', '`', '(', ')', ';', '.'])).filter(|w| w.contains('/') && w.contains('.')).map(str::to_owned).collect();
    };
    let read = |list: &str| serde_json::Deserializer::from_str(list).into_iter::<Vec<String>>().next()?.ok();
    // fail-open-allow: a list that does not read asks for nothing, so the no stands as it was said.
    read(list).or_else(|| read(&list.replace('\\', "\\\\").replace("\\\\\"", "\\\""))).unwrap_or_default()
}

/// A diff's lines with the `diff --git` line put in where a file begins without one: git, asked to count a hunk's lines
/// itself, reads the next file's `--- a/PATH` as a removed line of the hunk before it.
fn with_heads(patch: &str) -> String {
    let lines: Vec<&str> = patch.lines().collect();
    let mut out = String::new();
    let mut headed = false;
    for (k, line) in lines.iter().enumerate() {
        headed = line.starts_with("diff --git ") || headed && !line.starts_with("@@ ");
        if !headed {
            let next = lines.get(k + 1).copied().unwrap_or_default();
            let pair = match (line.strip_prefix("--- a/"), *line == "--- /dev/null", next.strip_prefix("+++ b/"), next == "+++ /dev/null") {
                (Some(old), _, Some(new), _) => Some((old.trim_end(), new.trim_end())),
                (_, true, Some(new), _) => Some((new.trim_end(), new.trim_end())),
                (Some(old), _, _, true) => Some((old.trim_end(), old.trim_end())),
                _ => None,
            };
            if let Some((old, new)) = pair {
                out.push_str(&format!("diff --git a/{old} b/{new}\n"));
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Read the model's answer: a fenced diff (or a bare one) is a patch, a line starting `NO:` is a no, else neither.
pub fn parse_answer(text: &str) -> Answer {
    match read_answer(text) {
        Answer::Patch(patch) => Answer::Patch(with_heads(&patch)),
        other => other,
    }
}

fn until_prose(text: &str) -> String {
    let heads = ["diff --git ", "index ", "new file mode ", "deleted file mode ", "old mode ", "new mode ", "similarity index ", "rename "];
    let patch: Vec<&str> = text.lines().take_while(|l| l.is_empty() || l.starts_with([' ', '+', '-', '@', '\\']) || heads.iter().any(|h| l.starts_with(h))).collect();
    patch.join("\n").trim_end_matches('\n').to_owned() + "\n"
}

fn read_answer(text: &str) -> Answer {
    for word in ["diff", "patch"] {
        let fence = format!("{FENCE}{word}");
        let mut from = 0;
        while let Some(rel) = text[from..].find(&fence) {
            let after = from + rel + fence.len();
            let Some((_, body)) = text[after..].split_once('\n') else { break };
            let closed = body.find(&format!("\n{FENCE}")).map(|e| e + 1);
            let end = closed.unwrap_or(body.len());
            let patch = if closed.is_some() { body[..end].to_owned() } else { until_prose(body) };
            if patch.contains("@@") {
                return Answer::Patch(patch);
            }
            from = text.len() - body.len() + end;
        }
    }
    // No fence, or not even git's own first line.
    let starts = |word: &str| text.match_indices(word).map(|(a, _)| a).find(|a| *a == 0 || text[..*a].ends_with('\n'));
    if let Some(at) = starts("diff --git ").or_else(|| starts("--- a/").filter(|a| text[*a..].contains("\n+++ b/"))) {
        let patch = until_prose(&text[at..]);
        if patch.contains("@@") {
            return Answer::Patch(patch);
        }
    }
    if let Some(at) = text.lines().position(|l| l.trim_start().starts_with("NO:")) {
        let rest = text.lines().skip(at).collect::<Vec<_>>().join("\n");
        let said = rest.split("need_files:").next().unwrap_or_default();
        let why: String = said.trim().trim_start_matches("NO:").trim().chars().take(800).collect();
        return Answer::No(why, need_files(&rest));
    }
    let need = need_files(text);
    if !need.is_empty() {
        return Answer::No("it asks for files it was not shown".into(), need);
    }
    Answer::Neither(text.chars().take(300).collect())
}

/// What the model said beside its diff, told with a no: a right cause saves its author the search though the patch failed.
fn prose(text: &str) -> String {
    let text = &crate::cure_edits::beside(text);
    let of_diff = |l: &&str| l.starts_with([' ', '+', '-', '@', '\\']) || ["diff", "index "].iter().any(|h| l.starts_with(h));
    let bare = text.contains("\n@@ ");
    let said: String = text.split(FENCE).step_by(2).flat_map(str::lines).filter(|l| !(bare && of_diff(l))).collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    if said.is_empty() { String::new() } else { format!("The model's word on the cause: {}", cap(&said, 700)) }
}

fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("tests/")
        || path.contains("/tests/")
        || path.contains("/testdata/")
        || path.contains("/fixtures/")
        || path.starts_with("blackbox/")
        || name.ends_with("_test.go")
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || (name.starts_with("test_") && name.ends_with(".py"))
        || name.ends_with("-test")
}

/// Removed lines that carry an assertion or a test's own attribute: a patch dropping one weakens a test.
const ASSERTION_WORDS: [&str; 9] = ["assert", "#[test]", "#[tokio::test", "should_panic", "expect_err", "t.Fatal", "t.Error", "t.Fail", "panic!("];
/// Removed whitespace-collapsed Rust test attributes (catches `#[ test ]`, `#[ cfg(test) ]`, `#[ tokio::test(...) ]`).
const ASSERTION_ATTRS: [&str; 4] = ["#[test]", "#[test(", "#[tokio::test", "#[cfg(test)]"];
/// Added lines that skip a test or silence a check or a lint.
const SKIP_WORDS: [&str; 12] = [
    "#[ignore", "t.Skip", ".Skip(", "pytest.mark.skip", "unittest.skip", "@skip", "#[cfg(any())]", "#[cfg(FALSE)]",
    "#[allow(", "#![allow(", "-allow:", "nolint",
];
/// Added whitespace-collapsed lowercase Rust skip/lint attributes (catches `#[ ignore ]`, `#[cfg(false)]`, `#[expect(...)]`).
const SKIP_ATTRS: [&str; 8] = [
    "#[ignore", "#[allow(", "#![allow(", "#[expect(", "#![expect(", "#[cfg(any())]", "#[cfg(false)]", "#[cfg(not(test))]",
];

/// Whether `new` is the line `old` with one thing changed: the struct pattern a `let` takes apart also names fields that were
/// added to it, as `field: _` or `..`. All from the `=` on, so the assertion too, is the same to the letter, the type and the
/// fields of old are the same, and no name is bound that was not: such a line fails where the old one failed.
fn only_pattern_grew(old: &str, new: &str) -> bool {
    let parts = |l: &str| -> Option<(String, Vec<String>, String)> {
        let (pattern, rest) = l.split_once(" = ")?;
        let (head, fields) = pattern.strip_suffix(" }")?.split_once(" { ")?;
        let path = head.trim_start().strip_prefix("let ")?;
        let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | ' '));
        let fields: Vec<String> = fields.trim_end_matches(',').split(", ").map(str::to_owned).collect();
        (plain(path) && fields.iter().all(|f| plain(f))).then(|| (head.to_owned(), fields, rest.to_owned()))
    };
    let (Some((head, was, rest)), Some((new_head, is, new_rest))) = (parts(old), parts(new)) else { return false };
    let mut left = was.iter().peekable();
    let last = is.len() - 1;
    let grew = is.iter().enumerate().all(|(k, f)| {
        left.next_if(|w| *w == f).is_some() || (f == ".." && k == last) || f.strip_suffix(": _").is_some_and(|name| !name.contains([':', ' ', '.']))
    });
    head == new_head && rest == new_rest && grew && left.next().is_none()
}

/// Scan one Rust line marking each byte outside string/raw-string/char literals and comments as code.
/// Also returns `true` if a top-level `;` has non-whitespace code after it (more than one statement on the line).
fn scan_rust_code(line: &str) -> (Vec<bool>, bool) {
    let b = line.as_bytes();
    let mut code = vec![false; b.len()];
    let (mut i, mut depth, mut saw_semi, mut multi_stmt) = (0usize, 0usize, false, false);
    while i < b.len() {
        if b[i] == b'/' && b.get(i + 1) == Some(&b'/') {
            break;
        }
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        if b[i] == b'"' {
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' {
                    i = (i + 2).min(b.len());
                } else if b[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if b[i] == b'r' && !i.checked_sub(1).is_some_and(|p| b[p].is_ascii_alphanumeric() || b[p] == b'_') {
            let mut j = i + 1;
            while j < b.len() && b[j] == b'#' {
                j += 1;
            }
            if b.get(j) == Some(&b'"') {
                let hashes = j - (i + 1);
                i = j + 1;
                while i < b.len() {
                    if b[i] == b'"' && b[i + 1..].starts_with(&vec![b'#'; hashes]) {
                        i += 1 + hashes;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }
        if b[i] == b'\'' {
            // Char literal ('x', '\'', '"', '\n') vs lifetime ('a).
            if b.get(i + 1) == Some(&b'\\') {
                if let Some(end) = b[i + 2..].iter().position(|&c| c == b'\'') {
                    i += 3 + end;
                    continue;
                }
            } else if b.get(i + 2) == Some(&b'\'') {
                i += 3;
                continue;
            }
        }
        code[i] = true;
        if saw_semi && !b[i].is_ascii_whitespace() {
            multi_stmt = true;
        }
        if b"([{".contains(&b[i]) {
            depth += 1;
        } else if b")]}".contains(&b[i]) {
            depth = depth.saturating_sub(1);
        } else if b[i] == b';' && depth == 0 {
            saw_semi = true;
        }
        i += 1;
    }
    (code, multi_stmt)
}

/// Immediate enclosing `(delim, byte_pos)` of `at` among `(` / `[` / `{` outside strings/comments.
fn enclosing_opener(b: &[u8], code: &[bool], at: usize) -> Option<(u8, usize)> {
    let (mut dp, mut db, mut dc) = (0usize, 0usize, 0usize);
    for j in (0..at).rev() {
        if !code[j] {
            continue;
        }
        let ch = b[j];
        if ch == b')' {
            dp += 1;
        } else if ch == b']' {
            db += 1;
        } else if ch == b'}' {
            dc += 1;
        } else if ch == b'(' {
            if dp == 0 {
                return Some((b'(', j));
            }
            dp -= 1;
        } else if ch == b'[' {
            if db == 0 {
                return Some((b'[', j));
            }
            db -= 1;
        } else if ch == b'{' {
            if dc == 0 {
                return Some((b'{', j));
            }
            dc -= 1;
        }
    }
    None
}

/// True only for neutral zero/empty defaults (never `true`, non-zero literals, or expressions referencing actuals like `got.x`).
fn is_neutral_field_value(value: &str) -> bool {
    matches!(
        value,
        "None"
            | "Option::None"
            | "false"
            | "0"
            | "0.0"
            | "\"\""
            | "vec![]"
            | "&[]"
            | "[]"
            | "Default::default()"
            | "Vec::new()"
            | "String::new()"
            | "BTreeMap::new()"
            | "BTreeSet::new()"
            | "HashMap::new()"
            | "HashSet::new()"
            | "PathBuf::new()"
    ) || value
        .strip_prefix('0')
        .is_some_and(|rest| matches!(rest, "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize" | "f32" | "f64" | ".0f32" | ".0f64"))
}

/// True when the token immediately preceding a `{` at `open` is an uppercase-initial Rust struct/variant path (`Swept {`, `Foo::Bar<T> {`).
fn brace_has_struct_type(b: &[u8], code: &[bool], open: usize) -> bool {
    let mut end = open;
    while end > 0 && code[end - 1] && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if end == 0 || !code[end - 1] {
        return false;
    }
    // Skip trailing generic args `<...>` if present (e.g. `Foo<T> {`).
    if b[end - 1] == b'>' {
        let mut depth = 0usize;
        while end > 0 && code[end - 1] {
            end -= 1;
            match b[end] {
                b'>' => depth += 1,
                b'<' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        while end > 0 && code[end - 1] && b[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
    }
    let mut start = end;
    while start > 0 && code[start - 1] && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
        start -= 1;
    }
    start < end && b[start].is_ascii_uppercase()
}

/// Whether `new` is the line `old` with one thing put in, to the letter: a `None` more among a plain function/method call's
/// arguments, or a neutral zero/empty field more at the end of a struct literal on a non-negated single-statement line.
/// Rust has no optional argument and no field left out unsaid, so what was asserted still is, and the old line did not compile
/// beside the new one.
fn only_an_argument_grew(old: &str, new: &str) -> bool {
    let field = |put: &str| {
        put.strip_prefix(", ").and_then(|f| f.split_once(": ")).is_some_and(|(name, value)| {
            !name.is_empty()
                && (name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && is_neutral_field_value(value)
        })
    };
    let Some(more) = new.len().checked_sub(old.len()).filter(|n| *n > 0) else { return false };
    let (code, multi_stmt) = scan_rust_code(old);
    if multi_stmt {
        return false;
    }
    let b = old.as_bytes();
    let code_only: String = old
        .bytes()
        .enumerate()
        .map(|(i, ch)| if code[i] && ch.is_ascii() { ch as char } else { ' ' })
        .collect();
    let compact_code: String = code_only.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let disallows_field_growth = code_only.contains("let ")
        || code_only.contains("match ")
        || code_only.contains("matches!")
        || code_only.contains("assert_ne!")
        || code_only.contains("debug_assert_ne!")
        || code_only.contains("!=")
        || compact_code.contains("assert!(!")
        || compact_code.contains("debug_assert!(!");
    old.char_indices().any(|(at, _)| {
        if !code[at] {
            return false;
        }
        let (before, after) = old.split_at(at);
        new.strip_prefix(before).and_then(|rest| rest.strip_suffix(after)).is_some_and(|put| {
            if put.len() != more {
                return false;
            }
            match put {
                ", None" | "None, " => {
                    let Some((b'(', open)) = enclosing_opener(b, &code, at) else { return false };
                    // Plain function/method call only: byte before `(` must be an ident/generic closer, never `!` (macro like `vec!(`/`assert!(`) or tuple.
                    let prev = b[..open]
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|&(j, ch)| code[j] && !ch.is_ascii_whitespace())
                        .map(|(_, &ch)| ch);
                    let plain_call = prev.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'>');
                    if !plain_call {
                        return false;
                    }
                    if put == ", None" {
                        let prev_arg = before.trim_end();
                        after.starts_with([',', ')']) && !prev_arg.ends_with(['(', ','])
                    } else {
                        before.ends_with('(') || before.ends_with(", ")
                    }
                }
                _ => {
                    if !field(put) || disallows_field_growth || !(after.starts_with(" }") || after.starts_with('}')) {
                        return false;
                    }
                    let Some((b'{', open)) = enclosing_opener(b, &code, at) else { return false };
                    brace_has_struct_type(b, &code, open)
                        && (open + 1..at).any(|j| code[j] && b[j] == b':')
                }
            }
        })
    })
}

/// The removed lines of a patch whose own replacement, in the same run of changed lines, is [`only_pattern_grew`] or
/// [`only_an_argument_grew`]: each needs a replacement of its own, in order, so no assertion is lost.
fn kept_assertions(patch: &str) -> std::collections::HashSet<usize> {
    let lines: Vec<&str> = patch.lines().collect();
    let run = |from: usize, sign: char, head: &str| (from..lines.len()).find(|&k| !lines[k].starts_with(sign) || lines[k].starts_with(head)).unwrap_or(lines.len());
    let mut kept = std::collections::HashSet::new();
    let mut i = 0;
    while i < lines.len() {
        let removed = run(i, '-', "--- ");
        let added = run(removed, '+', "+++ ");
        let mut next = removed;
        for k in i..removed {
            if let Some(at) = (next..added).find(|&a| only_pattern_grew(&lines[k][1..], &lines[a][1..]) || only_an_argument_grew(&lines[k][1..], &lines[a][1..])) {
                kept.insert(k);
                next = at + 1;
            }
        }
        i = added.max(i + 1);
    }
    kept
}

/// Why a patch weakens a test, or None. The check is code, not the model's word: a patch that removes an assertion or a
/// test attribute (but for [`kept_assertions`]), adds a skip, an ignore or a lint/check allowance, deletes or renames a test file, writes a symlink,
/// gitlink or binary diff, or edits/renames a check (`checks/`: its code, allow-lists and baselines) is refused before any
/// job runs, however green it might go.
pub fn weakens_a_test(patch: &str) -> Option<String> {
    let check_file = |p: &str| {
        p.starts_with("checks/").then(|| {
            format!("the patch edits {p}, a check (its code, allow-list or baseline): a cure never changes the check that judged it")
        })
    };
    let mut path = String::new();
    let mut deleting = false;
    let kept = kept_assertions(patch);
    for (at, line) in patch.lines().enumerate() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (a, b) = rest.rsplit_once(" b/").unwrap_or(("", rest));
            let a = a.strip_prefix("a/").unwrap_or(a);
            if let Some(why) = check_file(a) {
                return Some(why);
            }
            path = b.to_owned();
            deleting = false;
            if let Some(why) = check_file(&path) {
                return Some(why);
            }
            continue;
        }
        if let Some(old) = line.strip_prefix("rename from ") {
            let old = old.trim();
            if let Some(why) = check_file(old) {
                return Some(why);
            }
            if is_test_path(old) {
                return Some(format!("the patch renames the test file {old}"));
            }
            continue;
        }
        if line.starts_with("deleted file mode") {
            deleting = true;
            continue;
        }
        if let Some(mode) = line.strip_prefix("new file mode ").or_else(|| line.strip_prefix("new mode ")) {
            let mode = mode.trim();
            if mode == "120000" || mode == "160000" {
                return Some(format!("the patch writes non-regular mode {mode} in {path}: a cure only edits regular files"));
            }
            continue;
        }
        if line == "GIT binary patch" || (line.starts_with("Binary files ") && line.ends_with(" differ")) {
            return Some(format!("the patch carries a binary diff in {path}: a cure only makes readable text changes"));
        }
        if let Some(p) = line.strip_prefix("+++ ") {
            match p.trim() {
                "/dev/null" => deleting = true,
                b => {
                    deleting = false;
                    path = b.strip_prefix("b/").unwrap_or(b).to_owned();
                }
            }
            if let Some(why) = check_file(&path) {
                return Some(why);
            }
            if deleting && is_test_path(&path) {
                return Some(format!("the patch deletes the test file {path}"));
            }
            continue;
        }
        if let Some(p) = line.strip_prefix("--- ") {
            let p = p.trim();
            if p != "/dev/null" {
                path = p.strip_prefix("a/").unwrap_or(p).to_owned();
                if let Some(why) = check_file(&path) {
                    return Some(why);
                }
            }
            continue;
        }
        if let Some(removed) = line.strip_prefix('-').filter(|_| !kept.contains(&at)) {
            let compact: String = removed.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            // A Go program's own error carries the letters of a test's: "fmt.Errorf(".
            let words = removed.replace("fmt.Errorf(", "");
            if let Some(w) = ASSERTION_WORDS.iter().find(|w| words.contains(*w)).or_else(|| ASSERTION_ATTRS.iter().find(|w| compact.contains(*w))) {
                return Some(format!("the patch removes a line carrying {w:?} in {path}: {}", removed.trim()));
            }
        }
        if let Some(added) = line.strip_prefix('+') {
            let compact: String = added.chars().filter(|c| !c.is_ascii_whitespace()).map(|c| c.to_ascii_lowercase()).collect();
            if let Some(w) = SKIP_WORDS.iter().find(|w| added.contains(*w)).or_else(|| SKIP_ATTRS.iter().find(|w| compact.contains(*w))) {
                return Some(format!("the patch adds {w:?} in {path}, which skips a test or silences a check: {}", added.trim()));
            }
            let spaced = added.split_whitespace().collect::<Vec<_>>().join(" ");
            if spaced.contains("if false {") || spaced.contains("if False:") {
                return Some(format!("the patch adds a disabled branch in {path}: {}", added.trim()));
            }
        }
    }
    if deleting && is_test_path(&path) {
        return Some(format!("the patch deletes the test file {path}"));
    }
    None
}

/// Why another family reads this patch BEFORE it lands, or None: it changes the program only, and is read after. What a patch
/// does to a test, a limit, a setting or any file that is no program source could hide its own failure from the proof. In doubt
/// it is read first. `at_tip` is a file's text before the patch.
pub fn read_first(patch: &str, at_tip: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let number = |l: &str| l.bytes().any(|c| c.is_ascii_digit());
    let bare = |l: &str| l.chars().filter(|c| !c.is_ascii_digit() && *c != '_' && !c.is_whitespace()).collect::<String>();
    let bounds = |l: &str| ["const ", "static "].iter().any(|w| l.contains(w))
        || ["limit", "max", "min", "budget", "timeout", "deadline", "cap", "ceiling"].iter().any(|w| l.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|x| x == *w));
    let mut files = 0;
    for file in patch.split("diff --git ").skip(1) {
        files += 1;
        let path = file.lines().next().and_then(|l| l.rsplit_once(" b/")).map_or("", |(_, b)| b.trim());
        let stem = path.rsplit('/').next().unwrap_or(path).split('.').next().unwrap_or_default();
        let source = (path.starts_with("rust/crates/") && path.contains("/src/") && path.ends_with(".rs")) || (path.starts_with("go/") && path.ends_with(".go"));
        if !source || is_test_path(path) || stem.ends_with("tests") || stem.ends_with("test") {
            return Some(format!("it changes {path}, which is not program source alone"));
        }
        // In Rust a file's tests stand behind its first test attribute.
        let is_test = |l: &str| l.contains("#[test") || l.contains("::test]") || l.contains("cfg(test") || l.contains("cfg(all(test");
        let tests_from = at_tip(path).and_then(|t| t.lines().position(is_test)).map_or(usize::MAX, |i| i + 1);
        let (mut at, mut out, mut into) = (0, Vec::new(), Vec::new());
        for line in file.lines().skip_while(|l| !l.starts_with("@@")) {
            if let Some(hunk) = line.strip_prefix("@@ -") {
                at = hunk.split([',', ' ']).next().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
                continue;
            }
            let changed = line.strip_prefix(['+', '-']);
            if let Some(l) = changed {
                if at >= tests_from || is_test(l) {
                    return Some(format!("it changes a test in {path}"));
                }
                if number(l) && bounds(l) {
                    return Some(format!("it changes a limit in {path}: {}", l.trim()));
                }
                if line.starts_with('+') { into.push(l) } else { out.push(l) }
            }
            if !line.starts_with('+') {
                at = at.saturating_add(1);
            }
        }
        if let Some(l) = out.iter().find(|l| number(l) && into.iter().any(|i| i != *l && bare(i) == bare(l))) {
            return Some(format!("it changes a number in {path}: {}", l.trim()));
        }
    }
    (files == 0).then(|| "its files did not read".to_owned())
}

/// What a told patch says of its reading: the family that wrote it never is the one that reads it.
pub(crate) fn reading(first: Option<&str>) -> String {
    match first {
        Some(why) => format!("\nREAD FIRST: land it with `fleet land enter --read-first`, so a seat of another family than Qwen reads it before it lands, because {why}."),
        None => "\nIt changes the program only: land it first; a seat of another family than Qwen reads it within the hour.".to_owned(),
    }
}

/// The hunks of a diff: the file, and the first line and the number of lines on its old side.
fn hunks(patch: &str) -> Vec<(&str, usize, usize)> {
    let mut path = "";
    let mut out = Vec::new();
    for line in patch.lines() {
        if line.starts_with("diff --git ") || line == "--- /dev/null" {
            path = "";
        } else if let Some(p) = line.strip_prefix("--- a/") {
            path = p.trim_end();
        } else if let Some(p) = line.strip_prefix("+++ b/").filter(|_| path.is_empty()) {
            path = p.trim_end();
        } else if let Some(old) = line.strip_prefix("@@ -").and_then(|l| l.split(' ').next()) {
            let (from, many) = old.split_once(',').unwrap_or((old, "1"));
            if let (Ok(from), Ok(many)) = (from.parse(), many.parse()) {
                out.push((path, from, many));
            }
        }
    }
    out
}

/// How far from its own line numbers a loosely matched change may stand.
const STRAY_LINES: usize = 30;

/// Whether every hunk of a diff takes a line away, which its place is then known by.
fn all_remove(patch: &str) -> bool {
    let lines: Vec<&str> = patch.lines().collect();
    let (mut count, mut in_hunk, mut saw) = (0usize, false, false);
    for (k, line) in lines.iter().enumerate() {
        let header = line.starts_with("diff --git ") || (line.starts_with("--- ") && lines.get(k + 1).is_some_and(|n| n.starts_with("+++ ")));
        if header {
            if in_hunk && !saw {
                return false;
            }
            in_hunk = false;
        } else if line.starts_with("@@ ") {
            if in_hunk && !saw {
                return false;
            }
            count += 1;
            in_hunk = true;
            saw = false;
        } else if in_hunk && line.starts_with('-') {
            saw = true;
        }
    }
    count > 0 && (!in_hunk || saw)
}

/// The first change git's loose match put far from where the answer said, as file and line.
fn strays(asked: &str, out: &str) -> Option<(String, usize)> {
    let asked = hunks(asked);
    hunks(out)
        .into_iter()
        .find(|(path, at, _)| {
            !asked.iter().any(|(p, from, many)| {
                p == path && at.saturating_add(STRAY_LINES) >= *from && *at <= from.saturating_add(*many).saturating_add(STRAY_LINES)
            })
        })
        .map(|(path, at, _)| (path.to_owned(), at))
}

fn placed(patch: &str, read: &dyn Fn(&str) -> Option<String>) -> Option<Vec<(String, String)>> {
    let mut files: Vec<(String, String)> = Vec::new();
    for crate::cure_edits::Hunk { path, lines: hunk, .. } in crate::cure_edits::hunks(patch) {
        let text = match files.iter().find(|(p, _)| p == path) { Some((_, text)) => text.clone(), None => read(path)? };
        let lines: Vec<&str> = text.split('\n').collect();
        let old: Vec<&str> = hunk.iter().filter(|l| l.starts_with([' ', '-'])).map(|l| l[1..].trim_end()).filter(|l| !l.is_empty()).collect();
        let gone = hunk.iter().any(|l| l.starts_with('-') && !l[1..].trim().is_empty());
        // Where each old line stands when the first of them stands here.
        let fits = |from: usize| -> Option<Vec<usize>> {
            let mut next = (from..lines.len()).filter(|&n| !lines[n].trim().is_empty());
            old.iter().map(|o| next.next().filter(|&n| lines[n].trim_end() == *o)).collect()
        };
        let mut there = (0..lines.len()).filter(|&n| gone && lines[n].trim_end() == *old.first().unwrap_or(&"")).filter_map(fits);
        let (at, None) = (there.next()?, there.next()) else { return None };
        let mut out: Vec<&str> = lines[..at[0]].to_vec();
        let (mut nth, mut took) = (0, false);
        for l in &hunk {
            let (sign, rest) = l.split_at_checked(1).unwrap_or((" ", ""));
            match sign {
                "+" => out.push(rest),
                " " | "-" if !rest.trim().is_empty() => {
                    let from = if nth == 0 { at[0] } else { at[nth - 1] + 1 };
                    // An empty line goes with the lines around it, and stays beside one that stays.
                    if !(took && sign == "-") {
                        out.extend(&lines[from..at[nth]]);
                    }
                    took = sign == "-";
                    if !took {
                        out.push(lines[at[nth]]);
                    }
                    nth += 1;
                }
                _ => {}
            }
        }
        out.extend(&lines[at.last()? + 1..]);
        let text = out.join("\n");
        match files.iter_mut().find(|(p, _)| p == path) { Some((_, had)) => *had = text, None => files.push((path.to_owned(), text)) }
    }
    (!files.is_empty()).then_some(files)
}

/// The index as the tip's tree with these files in it.
fn with_files(repo: &Path, tip: &str, files: &[(String, String)], dir: &Path, index: &Path) -> Result<String, String> {
    let env = [("GIT_INDEX_FILE", index)];
    git(repo, &["read-tree", tip], &env)?;
    for (k, (path, text)) in files.iter().enumerate() {
        let part = dir.join(format!("placed-{k}.txt"));
        crate::atomic_write(&part, text.as_bytes(), true).map_err(|e| format!("the patch did not write: {e}"))?;
        let blob = git(repo, &["hash-object", "-w", "--no-filters", &part.to_string_lossy()], &[])?;
        let _ = std::fs::remove_file(&part);
        let mode = git(repo, &["ls-tree", "--format=%(objectmode)", tip, "--", path], &[])?;
        git(repo, &["update-index", "--cacheinfo", &format!("{},{},{path}", mode.trim(), blob.trim())], &env)?;
    }
    Ok(String::new())
}

/// An answer in edits as git's own diff of the tip. None: it holds no edit.
fn of_edits(repo: &Path, tip: &str, answer: &str, dir: &Path) -> Option<Result<String, String>> {
    let files = crate::cure_edits::made(answer, &|path| text_at(repo, tip, path))?;
    let index = dir.join("cure.index");
    let diff = files.and_then(|files| {
        with_files(repo, tip, &files, dir, &index)?;
        git(repo, &["diff", "--cached", "--full-index", "--no-renames", tip], &[("GIT_INDEX_FILE", index.as_path())])
    });
    let _ = std::fs::remove_file(&index);
    Some(diff.map_err(|why| format!("the patch does not apply to the tip: {why}")))
}

/// The patch as git makes it: the model's diff applied to the tip's tree in a scratch index (its hunk counts
/// recounted), and git's own diff of the tip against that tree. Err is git's words when it does not apply.
pub fn canonical_patch(repo: &Path, tip: &str, patch: &str, dir: &Path) -> Result<String, String> {
    let answer = dir.join("answer.diff");
    crate::atomic_write(&answer, patch.as_bytes(), true).map_err(|e| format!("the patch did not write: {e}"))?;
    let index = dir.join("cure.index");
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    git(repo, &["read-tree", tip], &env)?;
    let answer_s = answer.to_string_lossy().into_owned();
    // A model that has the lines right often miscopies the space before one or a word of a comment beside it: git may
    // match those looser.
    let strict = ["apply", "--cached", "--recount", "--whitespace=nowarn"];
    let mut loose = false;
    let removes = all_remove(patch);
    let applied = git(repo, &[&strict[..], &[&answer_s]].concat(), &env).or_else(|why| {
        loose = true;
        git(repo, &[&strict[..], &["--ignore-whitespace", &answer_s]].concat(), &env).or_else(|_| {
            if removes { git(repo, &[&strict[..], &["--ignore-whitespace", "-C1", &answer_s]].concat(), &env).map_err(|_| why) } else { Err(why) }
        })
    });
    let mut by_lines = false;
    let applied = applied.or_else(|why| {
        let files = placed(patch, &|path| text_at(repo, tip, path)).ok_or(why)?;
        by_lines = true;
        with_files(repo, tip, &files, dir, &index)
    });
    let tree = applied.and_then(|_| git(repo, &["write-tree"], &env));
    let _ = std::fs::remove_file(&index);
    let tree = tree.map_err(|why| format!("the patch does not apply to the tip: {why}"))?;
    let tree = tree.trim();
    let raw = git(repo, &["diff-tree", "-r", "--raw", "--no-renames", tip, tree], &[])?;
    for line in raw.lines() {
        let Some((meta, path)) = line.split_once('\t') else { continue };
        let new_mode = meta.split_whitespace().nth(1).unwrap_or_default();
        if !matches!(new_mode, "000000" | "100644" | "100755") {
            return Err(format!("the patch writes non-regular mode {new_mode} at {path}: a cure only edits regular files"));
        }
    }
    let out = git(repo, &["diff", "--full-index", "--no-renames", tip, tree], &[])?;
    if out.trim().is_empty() {
        return Err("the patch changes nothing".into());
    }
    if let Some((path, at)) = (!by_lines && (loose || !removes)).then(|| strays(patch, &out)).flatten() {
        return Err(format!("the patch does not apply to the tip: the lines beside its change in {path} are not the tip's where it says; they are only like those near line {at}"));
    }
    if out.lines().any(|l| l.starts_with("Binary files ") && l.ends_with(" differ")) {
        return Err("the patch carries a binary diff: a cure only makes readable text changes".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------------
// One cure: context, step, checks, proof.
// ---------------------------------------------------------------------------------------------------------------------

/// A cure's end: a proven patch, a plain no the author is told, or a box that cannot cure at all (no repo, no bridge,
/// no model endpoint, the model down), recorded but told to nobody, since it says nothing about the author's red.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// `on`: the main it was proven on. Empty: on the tip alone.
    Patch { patch: String, job: String, red_job: String, on: String },
    No(String),
    Unready(String),
    /// A stop placed while the cure ran, by its id: no end at all. The red stays due and goes on when the stop is lifted.
    Held(String),
}

/// What one cure reads besides its red: the settings' answers, the Fab it asks, and the bridge.
pub struct CureEnv<'a> {
    /// `fire.repo`: the checkout the lane's tip is read from and its proof jobs ship from.
    pub repo: String,
    /// The seat's own local proxy `fire.cure_model` names, asked as a runner; Err is why there is none.
    pub door: Result<crate::superfan::SeatDoor, String>,
    pub bridge: Result<PathBuf, String>,
    /// The budget and the day's cap the request is held to (`fire.budget_*`, `fire.cures_per_day`).
    pub(crate) cfg: FireConfig,
    pub fab: &'a dyn Fab,
    /// `fire.prove_in_rooms`: a patch for what did not compile is proven by the landing engine first.
    pub rooms: bool,
    pub home: &'a FireHome,
    /// The landing engine's stores of this repo's projects: a change it judged is there merged onto main.
    pub stores: Vec<PathBuf>,
    /// Main as it is now, by the landing engine's log, and the store that has it.
    pub main: &'a dyn Fn() -> Option<(PathBuf, String)>,
    /// Tells the red's author that a cure is tried and answers when its end is due, in epoch seconds; told once, however often asked.
    pub begin: &'a dyn Fn() -> u64,
    /// Tells him at that time that his patch is written and its proof still runs; told once, however often asked.
    pub late: &'a (dyn Fn() + Sync),
    /// Whether main's red is over by now: no proof is spent on it then.
    pub over: &'a dyn Fn() -> bool,
}

/// Does the work, and says so once it takes longer than this.
fn or_late<T>(within: u64, late: &(dyn Fn() + Sync), work: impl FnOnce() -> T) -> T {
    let (done, ended) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(move || {
            if ended.recv_timeout(Duration::from_secs(within)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                late();
            }
        });
        let got = work();
        drop(done);
        got
    })
}

fn note(home: &FireHome, id: &str, kind: &str, payload: Value) {
    let _ = home.record_event(id, kind, payload, crate::now_secs());
}

/// The longest answer a cure asks for: a whole patch and its reason. Its price is in every request's.
const MAX_ANSWER_TOKENS: u64 = 4096;
const LONG_ANSWER_TOKENS: u64 = 8192;
const MANY_ERRORS: usize = 8;

/// Characters to one token, for pricing a prompt before any endpoint has counted it: the measured divisor
/// fleetd-front's contextloop.rs uses, low enough that code and logs are not under-priced.
const CHARS_PER_TOKEN: f64 = 2.7;

/// The ledger kind of the one time a red proof goes back to the model.
const AGAIN: &str = "again";

/// The ledger kind of a cure's one model request, written before it is sent.
const REQUEST: &str = "request";

/// The ledger kind of a cure a stop held: `at` says before which step, `no` the first answer when that step is the look.
pub(crate) const HELD: &str = "cure_held";

/// The stop that holds the trajectory `id` now. Stops that do not read hold it: a corrupt ledger never reads as no stop.
fn held(home: &FireHome, id: &str) -> Option<String> {
    match home.active_stops(Some(id)) {
        Ok(stops) => stops.into_iter().next().map(|s| s.stop_id),
        Err(e) => Some(format!("the stops do not read ({e})")),
    }
}

/// Held over the count and the `request` event it admits, so cures running together cannot pass the cap together.
static ADMIT: Mutex<()> = Mutex::new(());

/// The shortest answer a request after a look is worth asking for; the first is always priced at the longest.
const LEAST_LATER_TOKENS: u64 = 2048;

/// The cures that asked the model since `day`, and how many of today's cure ledgers do not read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CuresToday {
    pub asked: u64,
    pub unread: u64,
}

/// Count the day's cures from their own ledgers, but for `own`. The fire home also keeps thousands of other trajectories,
/// most in an older form, so no `record.json` is opened: a cure's folder is named `land-`, its ledger is opened only when
/// it was written since `day`, and one that does not read then is counted apart.
pub fn cures_today(home: &FireHome, day: u64, own: &str) -> Result<CuresToday, String> {
    let mut count = CuresToday::default();
    for entry in std::fs::read_dir(home.root().join("traj")).map_err(|e| format!("readdir traj: {e}"))? {
        let Ok(entry) = entry else {
            count.unread += 1;
            continue;
        };
        let Some(id) = entry.file_name().to_str().filter(|n| n.starts_with("land-") && *n != own).map(str::to_owned) else { continue };
        match std::fs::metadata(entry.path().join("log.jsonl")).and_then(|m| m.modified()) {
            Ok(at) if at.duration_since(std::time::UNIX_EPOCH).is_ok_and(|d| d.as_secs() < day) => {}
            Ok(_) => match home.log_ledger(&id).verify_and_read() {
                Ok(events) => count.asked += u64::from(events.iter().any(|e| e.kind == REQUEST && e.ts >= day)),
                Err(_) => count.unread += 1,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => count.unread += 1,
        }
    }
    Ok(count)
}

/// Admit one model request on the trajectory `id` and answer the longest answer it may ask, or say which setting refuses it.
fn admit(home: &FireHome, id: &str, cfg: &FireConfig, arm: &str, prompt: &str, (later, longest): (bool, u64)) -> Result<u64, Verdict> {
    let unread = |e: String| Verdict::Unready(format!("the cure's own record does not read: {e}"));
    let events = home.log_ledger(id).verify_and_read().map_err(|e| unread(e.to_string()))?;
    let count = |e: &crate::fire::SealedEntry, key: &str| e.payload[key].as_u64().unwrap_or(0);
    let used: u64 = events
        .iter()
        .filter(|e| e.kind == "step")
        .map(|e| cfg.weighted_tokens(count(e, "prompt_tokens"), count(e, "completion_tokens")))
        .fold(0u64, u64::saturating_add);
    let prompt_tokens = ((prompt.chars().count() + SYSTEM.chars().count()) as f64 / CHARS_PER_TOKEN).ceil() as u64;
    let left = cfg.budget_tokens.saturating_sub(used.saturating_add(prompt_tokens)) as f64 / cfg.budget_output_weight;
    let answer = if later { (left as u64).clamp(LEAST_LATER_TOKENS, longest) } else { longest };
    let price = used.saturating_add(cfg.weighted_tokens(prompt_tokens, answer));
    if price > cfg.budget_tokens {
        return Err(Verdict::No(format!(
            "over budget, so no model was asked: {used} used, about {prompt_tokens} prompt tokens and an answer of up to {answer} weigh {price} > fire.budget_tokens ({})",
            cfg.budget_tokens
        )));
    }
    let now = crate::now_secs();
    let day = now - now % 86_400;
    let _held = ADMIT.lock().unwrap_or_else(|e| e.into_inner());
    let uncounted = |e: String| Verdict::Unready(format!("the cures already run cannot be counted: {e}"));
    let own: Vec<u64> = events.iter().filter(|e| e.kind == REQUEST).map(|e| e.ts).collect();
    if own.len() as u64 >= cfg.budget_requests {
        return Err(Verdict::No(format!("budget exhausted: {} >= fire.budget_requests ({})", own.len(), cfg.budget_requests)));
    }
    // A ledger that does not read counts as a cure: it can close the cap early, never open it, and stops no cure under it.
    let mut today = CuresToday::default();
    if !own.iter().any(|ts| *ts >= day) {
        today = cures_today(home, day, id).map_err(uncounted)?;
        if today.asked.saturating_add(today.unread) >= cfg.cures_per_day {
            return Err(Verdict::No(format!(
                "the day's cap is reached, so no model was asked: {} cures since 00:00 UTC and {} cure ledgers that do not read >= fire.cures_per_day ({})",
                today.asked, today.unread, cfg.cures_per_day
            )));
        }
    }
    home.record_event(id, REQUEST, json!({"asked": arm, "prompt_tokens_est": prompt_tokens, "max_tokens": answer, "price": price, "cures_today": today.asked, "unread": today.unread}), now)
        .map(|_| answer)
        .map_err(|(_, why)| Verdict::Unready(format!("the request did not record: {why}")))
}

/// The model maker's own effort levels, from the one a cure begins at: a request whose whole answer went to
/// thinking is made again at the next one.
const EFFORTS: [&str; 2] = ["low", "none"];

/// The step: the request on the bridge's stdin, its JSON answer read back.
fn step(bridge: &Path, door: &crate::superfan::SeatDoor, (system, prompt): (&str, &str), (most, within): (u64, u64), effort: &str, id: &str) -> Result<Value, String> {
    let request = json!({"url": door.url, "key": door.key, "runner": id, "model": door.model, "system": system, "prompt": prompt, "max_tokens": most, "effort": effort, "timeout_s": within.min(240)});
    let mut env = BTreeMap::new();
    env.insert(crate::fire_store::TRAJ_ENV.to_string(), id.to_string());
    let StepAnswer { answer, failure } = crate::fire::run_step(bridge, &request.to_string(), &env);
    if !failure.is_empty() {
        return Err(failure);
    }
    let line = answer.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
    serde_json::from_str::<Value>(line)
        .map_err(|_| format!("no answer: {} wrote no JSON line ({})", bridge.display(), answer.chars().take(200).collect::<String>()))
}

/// About twelve thousand tokens, what one round of looks may add to the request. At 16,000 a range of 170 lines came back as 85,
/// and the next look asked for the other half.
const LOOK_CHARS: usize = 40_000;

/// What git grep finds for a look's words at the tip. "a|b" means either one to who writes it, and a basic expression finds nothing for it.
fn grep_at(repo: &Path, tip: &str, words: &str, folder: &str) -> String {
    let find = |kind: &str, words: &str| git(repo, &["grep", "-n", "-I", kind, "-e", words, tip, "--", folder], &[]).unwrap_or_default();
    let either = words.replace("\\|", "").contains('|');
    let found = if either { find("-E", words) } else { find("-G", words) };
    if either && found.is_empty() { find("-G", &words.replace('|', "\\|")) } else { found }
}

/// The lines `from..=to` of a file, numbered, whole lines while they fit in `most`, with where they stand in the file.
fn lines_of(text: &str, from: usize, to: usize, most: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let (from, to) = (from.clamp(1, lines.len().max(1)), to.min(lines.len()));
    let mut out = String::new();
    let mut last = from - 1;
    for (k, line) in lines.iter().enumerate().take(to).skip(from - 1) {
        if out.len() + line.len() + 8 > most {
            break;
        }
        out.push_str(&format!("{}: {line}\n", k + 1));
        last = k + 1;
    }
    format!("(lines {from} to {last} of {})\n{out}", lines.len())
}

/// The most a proof's red adds to the request, but for the patch itself: what the run said, then the lines it names.
const PROOF_SAYS_CHARS: usize = 12_000;

/// The tree of the tip with `patch` in: a proof's red counts its lines there.
pub(crate) fn patched(repo: &Path, tip: &str, patch: &Path, dir: &Path) -> Result<String, String> {
    let index = dir.join("proof.index");
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    let tree = git(repo, &["read-tree", tip], &env)
        .and_then(|_| git(repo, &["apply", "--cached", "--whitespace=nowarn", &patch.to_string_lossy()], &env))
        .and_then(|_| git(repo, &["write-tree"], &env));
    let _ = std::fs::remove_file(&index);
    tree.map(|t| t.trim().to_owned())
}

/// A commit under no name, so no lane has it. The same tree on the same parent is the same commit, and a proof of it the same job.
fn made(repo: &Path, tree: &str, parent: &str) -> Result<String, String> {
    made_as(repo, tree, parent, 1_767_225_600, "a patch that is tried and lands nothing")
}

/// The same with its own words, at a time that does not change when it is made again.
pub(crate) fn made_as(repo: &Path, tree: &str, parent: &str, at: i64, words: &str) -> Result<String, String> {
    let at = format!("@{at} +0000");
    let args = ["-c", "user.name=cure-a-red", "-c", "user.email=cure-a-red@localhost", "commit-tree", tree, "-p", parent, "-m", words];
    git(repo, &args, &[("GIT_AUTHOR_DATE", Path::new(&at)), ("GIT_COMMITTER_DATE", Path::new(&at))]).map(|c| c.trim().to_owned())
}

/// Main as it is now with the red's change and the patch in: what the door will judge. Ok(None): main is not known
/// here. Err: main no longer takes it, and why.
fn on_main(red: &LandRed, judged: bool, (repo, patch): (&Path, &str), main: Option<(PathBuf, String)>, program: &OsStr) -> Result<Option<(String, String)>, String> {
    let Some((store, head)) = main else { return Ok(None) };
    let in_main = red.lane.starts_with(crate::resident::MAIN) && !red.lane.starts_with(crate::resident::OUT);
    // What the change is measured from: nothing for one that main has, main before it for one the engine merged there.
    let base = if in_main {
        red.tip.clone()
    } else if judged || red.lane.starts_with(crate::resident::OUT) {
        red.base.clone()
    } else {
        String::new()
    };
    let merged = |commit: &str| {
        brought(repo, &head, std::slice::from_ref(&store)).then_some(())?;
        let base = if base.is_empty() { git(repo, &["merge-base", &head, commit], &[]).ok()?.trim().to_owned() } else { base.clone() };
        merge_over_base(repo, program, &head, commit, &base)
    };
    let on = format!("main at {}", head.chars().take(12).collect::<String>());
    match merged(patch) {
        Some(Ok(tree)) => Ok(made(repo, &tree, &head).ok().map(|commit| (commit, on))),
        Some(Err(files)) if merged(&red.tip).is_some_and(|m| m.is_err()) => Err(format!("{on} no longer takes your change itself ({files}): merge main into your lane first")),
        Some(Err(files)) => Err(format!("{on} no longer takes the patch: it has other lines there now ({files})")),
        None => Ok(None),
    }
}

/// `head` and `commit` merged as main would take them, over `base`: the tree, or the files that clash.
fn merge_over_base(repo: &Path, program: &OsStr, head: &str, commit: &str, base: &str) -> Option<Result<String, String>> {
    let side = |of: &str| -> Option<String> {
        let tree = git(repo, &["rev-parse", "--verify", &format!("{of}^{{tree}}")], &[]).ok()?.trim().to_owned();
        made(repo, &tree, base).ok()
    };
    let (left, right) = (side(head)?, side(commit)?);
    let mut cmd = Command::new(program);
    cmd.arg("-C").arg(repo).args(["merge-tree", "--write-tree", "--name-only", "--no-messages", &left, &right]).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let got = run_bounded(&mut cmd, None, Duration::from_secs(60), 1 << 20).ok()?;
    let text = got.out_text();
    let mut lines = text.lines().map(str::to_owned);
    let tree = lines.next()?;
    match got.code() {
        Some(0) => Some(Ok(tree)),
        Some(1) => Some(Err(lines.filter(|l| !l.is_empty()).take(5).collect::<Vec<_>>().join(", "))),
        _ => None,
    }
}

/// Whether this patch, proven before the change behind the red was named, still goes onto main with that change.
pub(crate) fn still_fits(red: &LandRed, repo: &Path, patch: &Path, dir: &Path, main: Option<(PathBuf, String)>, program: &OsStr) -> bool {
    patched(repo, &red.tip, patch, dir).and_then(|tree| made(repo, &tree, &red.tip)).is_ok_and(|commit| on_main(red, false, (repo, &commit), main, program).is_ok())
}

/// How long the landing engine is waited for: a room to spare within 20 s, then nine of ten type checks there took 93 s or less.
const TRY_S: u64 = 110;

/// The proof of a patch for what did not compile, where every change is checked as it comes in: the whole tree on
/// main as it is now, in a warm room. There it took 27 to 37 s at the middle of 2,552 checks, as a job of its own
/// 147 s.
fn in_a_room(red: &LandRed, repo: &Path, commit: &str, env: &CureEnv<'_>, left: u64) -> Result<Proved, String> {
    let has = |store: &&PathBuf| git(store, &["cat-file", "-e", &format!("{}^{{commit}}", red.tip)], &[]).is_ok();
    let project = env.stores.iter().find(has).and_then(|s| s.file_name()?.to_str()).ok_or("no landing engine judged this tree")?;
    let tried = env.fab.try_out(&TryAsk { project, from: repo, commit, by: &red.seat, wait: Duration::from_secs(left.min(TRY_S)) })?;
    let builds = tried.builds.ok_or_else(|| tried.line.clone())?;
    Ok(Proved { job: tried.file, exit: Some(i32::from(!builds)), said: tried.line })
}

/// A run by the name its reader can look it up with: a room's is the file that holds what it printed.
pub(crate) fn run_name(job: &str) -> String {
    match job {
        "" => "Fab job none".into(),
        file if file.starts_with('/') => format!("the landing engine's own check ({file})"),
        job => format!("Fab job {job}"),
    }
}

/// The json file a patch leaves unreadable, in the parser's words: seen in a second, where a proof of it takes a
/// minute. A file that did not read before is not the patch's.
fn broken_json(repo: &Path, tip: &str, patch: &str, dir: &Path) -> Option<String> {
    let files: Vec<&str> = patch.lines().filter_map(|l| l.strip_prefix("+++ b/")).filter(|p| p.ends_with(".json")).collect();
    let at = dir.join("json.diff");
    if files.is_empty() || crate::atomic_write(&at, patch.as_bytes(), true).is_err() {
        return None;
    }
    let tree = patched(repo, tip, &at, dir).ok()?;
    let fault = |tree: &str, path: &str| git(repo, &["show", &format!("{tree}:{path}")], &[]).ok().and_then(|t| serde_json::from_str::<Value>(&t).err().map(|e| (t, e)));
    files.into_iter().find_map(|path| {
        let (text, e) = fault(&tree, path).filter(|_| fault(tip, path).is_none())?;
        Some(format!("with the patch in, {path} is no json: {e}\n{}", window(&text, Some(e.line()), 6)))
    })
}

/// What a red proof tells the model: the run's own words, the lines it names and those the patch changed, as they stand with the
/// patch in, and where the change that brought the red speaks of a name the first red did not have.
fn proof_says(red: &LandRed, repo: &Path, ctx: &Context, (patch, tree): (&str, &str), log: &str) -> String {
    let found = failures(log, &red.ids);
    let said = message(&found, Some(log));
    let words = if found.iter().all(|f| f.rank == 3) { shown(&[], log) } else { shown(&found, log) };
    let holds = |p: &str| git(repo, &["cat-file", "-e", &format!("{tree}:{p}")], &[]).is_ok();
    let mut asked: Vec<String> = Vec::new();
    let mut path = "";
    for line in patch.lines() {
        if line.starts_with("diff --git ") || line == "+++ /dev/null" {
            path = "";
        } else if let Some(p) = line.strip_prefix("+++ b/") {
            path = p.trim_end();
        } else if !path.is_empty() {
            if let Some(from) = line.strip_prefix("@@ ").and_then(|l| l.split('+').nth(1)?.split([',', ' ']).next()?.parse::<usize>().ok()) {
                asked.push(format!("{path}:{}-{}", from.saturating_sub(8).max(1), from.saturating_add(20)));
            }
        }
    }
    asked.truncate(WINDOWS);
    let named = named_paths(&[], &said, &ctx.changed, &holds);
    asked.extend(named.iter().take(WINDOWS).filter_map(|(p, line)| line.map(|l| format!("{p}:{}-{}", l.saturating_sub(12).max(1), l + 6))));
    for name in names_in(&said).iter().filter(|n| !ctx.names.contains(n)).take(3) {
        asked.extend(ctx.near.iter().filter(|p| !is_test_path(p)).take(2).map(|p| format!("grep:{name}@{p}")));
    }
    let errors = error_places(log, PROOF_SAYS_CHARS / 2, &|p| git(repo, &["show", &format!("{tree}:{p}")], &[]).ok());
    let shown = if errors.is_empty() { looks(repo, tree, ctx, &asked.iter().collect::<Vec<_>>()) } else { errors };
    format!("{words}\n\nThe lines it names, with your patch in:\n{}", cap(&shown, PROOF_SAYS_CHARS))
}

/// One round of looks at the tip, as the model asked them (a file, a range of its lines, a
/// grep: the looks a cure had before the port): what each shows, and the looks themselves. A path the tip does not hold says so, with the paths it may have meant.
fn looks(repo: &Path, tip: &str, ctx: &Context, asked: &[&String]) -> String {
    let blob = |p: &str| git(repo, &["cat-file", "-t", &format!("{tip}:{p}")], &[]).is_ok_and(|t| t.trim() == "blob");
    let share = LOOK_CHARS / asked.len().max(1);
    let mut held: Option<Vec<String>> = None;
    let mut out = String::new();
    for ask in asked {
        if let Some(rest) = ask.strip_prefix("grep:") {
            let (words, folder) = rest.rsplit_once('@').filter(|(w, f)| !w.is_empty() && f.chars().all(is_path_char)).unwrap_or((rest, "."));
            let folder = if folder.is_empty() { "." } else { folder };
            let found = grep_at(repo, tip, words, folder);
            let found: String = found.lines().filter_map(|l| l.split_once(':')).map(|(_, l)| l.chars().take(240).collect::<String>() + "\n").collect();
            let found = if found.is_empty() { "nothing\n".to_owned() } else { cap(&found, share) };
            out.push_str(&format!("--- {ask} ---\n{found}\n"));
            continue;
        }
        // A name asked for in the words of a tool it does not have.
        if let Some(name) = ask.split_once(" def ").or_else(|| ask.split_once(" refs ")).map(|(_, n)| n.trim()).filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            let found: String = grep_at(repo, tip, &format!("\\b{name}\\b"), ".").lines().filter_map(|l| l.split_once(':')).map(|(_, l)| l.chars().take(240).collect::<String>() + "\n").collect();
            out.push_str(&format!("--- {ask} ---\n{}\n", cap(&found, share)));
            continue;
        }
        let (path, at) = match ask.rsplit_once(':') {
            Some((path, at)) if at.starts_with(|c: char| c.is_ascii_digit()) => (path, Some(at)),
            _ => (ask.as_str(), None),
        };
        let path = path.trim_start_matches("./");
        let named = blob(path).then(|| path.to_owned());
        let named = named.or_else(|| named_paths(std::slice::from_ref(ask), "", &ctx.changed, &blob).into_iter().next().map(|(p, _)| p));
        let mut near = Vec::new();
        if named.is_none() {
            let all = held.get_or_insert_with(|| {
                git(repo, &["ls-tree", "-r", "--name-only", tip], &[]).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
            });
            near = all.iter().filter(|p| p.starts_with(path) || p.ends_with(&format!("/{path}"))).take(30).cloned().collect();
        }
        let Some(path) = named.or_else(|| (near.len() == 1).then(|| near[0].clone())) else {
            let near = if near.is_empty() { "nothing near it".to_owned() } else { near.join("\n") };
            out.push_str(&format!("--- {ask}: the tip holds no such file; it holds ---\n{near}\n"));
            continue;
        };
        let Ok(text) = git(repo, &["show", &format!("{tip}:{path}")], &[]) else { continue };
        let mut ends = at.unwrap_or_default().split('-').filter_map(|n| n.trim().parse::<usize>().ok());
        let shown = match (ends.next(), ends.next()) {
            _ if text.len() + 8 * text.lines().count() <= share => lines_of(&text, 1, usize::MAX, share),
            (Some(from), Some(to)) => lines_of(&text, from, to, share),
            (Some(line), None) => window_in(&text, Some(line), 200, share),
            // A file too long to show whole: around the lane's first change in it, else around the first line with a name of
            // the red's, else its top.
            _ => {
                let diff = git(repo, &["diff", "-U0", &ctx.merge_base, tip, "--", &path], &[]).unwrap_or_default();
                let line = diff.lines().find(|l| l.starts_with("@@ ")).and_then(|l| l.split('+').nth(1)?.split([',', ' ']).next()?.parse::<usize>().ok())
                    .or_else(|| text.lines().position(|l| ctx.names.iter().any(|n| l.contains(n.as_str()))).map(|k| k + 1));
                match line {
                    Some(line) => format!("(of {} lines)\n{}", text.lines().count(), window_in(&text, Some(line), 200, share)),
                    None => lines_of(&text, 1, usize::MAX, share),
                }
            }
        };
        out.push_str(&format!("--- {path} at the tip ---\n{shown}\n"));
    }
    out
}

/// The reds rerun alone on one tree: a test by its name in its own test binary, and it must have run and passed; a Go test by
/// the landing engine's own runner of one; a part that does not compile by the compiler. None when a red has no such command: the failing job's own command proves it then.
pub fn reds_alone(red: &LandRed) -> Option<Vec<String>> {
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'));
    let mut tests: BTreeMap<(String, String), Vec<&str>> = BTreeMap::new();
    let mut parts: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let (mut workspace, mut beside) = (false, false);
    // A Go test, of a module or of checks: its program is a package's path, which no cargo target can be named.
    let mut others: BTreeMap<(String, &str), Vec<&str>> = BTreeMap::new();
    for id in &red.ids {
        let (target, rest) = id.split_once(':')?;
        if target == "types" {
            // The engine names a part by its folder, and one that holds them all when a manifest changed.
            match rest.strip_prefix("rust/crates/").filter(|p| plain(p)) {
                Some(part) => { parts.insert(part); }
                None if matches!(rest, "rust" | ".") => workspace = true,
                // A file outside every part that some part reads (a ledger, a rule): the engine compiles them all for it.
                None if !rest.starts_with("rust/") => beside = true,
                None => return None,
            }
            continue;
        }
        let (file, name) = rest.split_once("::")?;
        let part = if file == "src/lib.rs" { target.replace('_', "-") } else { file.strip_prefix("rust/crates/")?.split_once("/tests/")?.0.to_owned() };
        if !plain(target) {
            let quoted = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || " _:-./()".contains(c));
            if ![name, target, &part].into_iter().all(quoted) {
                return None;
            }
            others.entry((part, target)).or_default().push(name);
            continue;
        }
        if ![name, &part].into_iter().all(plain) {
            return None;
        }
        let of = if file == "src/lib.rs" { "--lib".to_owned() } else { format!("--test {target}") };
        tests.entry((part, of)).or_default().push(name);
    }
    let mut steps: Vec<String> = tests.iter().map(|((part, of), names)| format!("red_tests {part} '{of}' {}", names.join(" "))).collect();
    // Many of one program in one run: a program that does not build has them all red, and one by one they outlast the cure.
    steps.extend(others.iter().map(|((part, program), names)| {
        let one = if names.len() == 1 { "--one " } else { "" };
        format!("python3 scripts/land-tests {one}'{part}' '{program}' '{}'", names.join("' '"))
    }));
    if beside && !workspace && parts.is_empty() {
        return None;
    }
    if workspace || beside {
        steps.push("cd rust && cargo check --locked --all-targets --workspace".to_owned());
    } else if !parts.is_empty() {
        let flags: String = parts.iter().map(|p| format!(" -p {p}")).collect();
        steps.push(format!("cd rust && cargo check --locked --all-targets{flags}"));
    }
    // Only a proof that runs tests carries their function: fab reads a command by the programs in it, and a type check
    // that names cargo test anywhere is a test run to it, which recompiles every crate whole (job.incremental, check=on).
    let head = if tests.is_empty() { "" } else { RED_TESTS };
    let script = format!("{head}rc=0
{}
exit $rc", steps.iter().map(|s| format!("( {s} ) || rc=1")).collect::<Vec<_>>().join("
"));
    (!steps.is_empty()).then(|| vec!["bash".into(), "-c".into(), script])
}

/// Parts the compiler refused, proven by the compiler alone on them and on what the patch touches, with all their
/// tests. Whether the others still compile the door asks of every change, in a warm room, as it comes in again.
/// None where the engine's run names no such part or the patch leaves the parts' folders: all of them then.
fn compiled_alone(red: &LandRed, log: &str, patch: &str) -> Option<Vec<String>> {
    let mut parts: std::collections::BTreeSet<&str> = log.lines().filter_map(|l| Some(l.split_once("could not compile `")?.1.split_once('`')?.0)).collect();
    if parts.is_empty() {
        return None;
    }
    for line in patch.lines().filter_map(|l| l.strip_prefix("diff --git a/")) {
        parts.insert(line.split_once(" b/")?.1.strip_prefix("rust/crates/")?.split_once('/')?.0);
    }
    reds_alone(&LandRed { ids: parts.iter().map(|p| format!("types:rust/crates/{p}")).collect(), ..red.clone() })
}

/// Runs named tests of one package's test binary; each must have run and passed, so a renamed, ignored or removed
/// test is red.
const RED_TESTS: &str = "red_tests() { local p=$1 of=$2 out n; shift 2; out=$(mktemp)
  (cd rust && cargo test --locked -p \"$p\" $of -- --test-threads=1 --exact \"$@\") 2>&1 | tee \"$out\"
  [ \"${PIPESTATUS[0]}\" = 0 ] || { rm -f \"$out\"; return 1; }
  n=$(grep -Eo 'test result: ok\\. [0-9]+ passed; 0 failed' \"$out\" | tail -n 1 | tr -dc '0-9 ' | awk '{print $1}'); rm -f \"$out\"
  [ \"$n\" = $# ] || { echo \"$# red tests were asked and ${n:-none} passed: $*\"; return 1; }; }
";

/// The red on the tree the engine judged: the change merged onto main, which is not the lane's tip. The engine's
/// own commit of that merge stands for the tip in every read and every proof, so the model sees the lines the
/// failure names and a proof reruns what was red. It is in the engine's store alone, so it is brought here first,
/// under no name. None when there is none, or it does not come: the tip answers then.
fn as_judged(red: &LandRed, repo: &Path, stores: &[PathBuf]) -> Option<LandRed> {
    let judged = Some(&red.judged).filter(|j| j.len() == 40 && j.chars().all(|c| c.is_ascii_hexdigit()))?;
    brought(repo, judged, stores).then(|| LandRed { tip: judged.clone(), ..red.clone() })
}

/// Whether `repo` has this commit, from one of the engine's stores if it had not.
fn brought(repo: &Path, commit: &str, stores: &[PathBuf]) -> bool {
    let here = || git(repo, &["cat-file", "-e", &format!("{commit}^{{commit}}")], &[]).is_ok();
    let bring = |store: &PathBuf| {
        let from = store.display().to_string();
        git(repo, &["-c", "maintenance.auto=false", "-c", "gc.auto=0", "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", &from, commit], &[]).is_ok() && here()
    };
    here() || stores.iter().any(bring)
}

/// Prints what cargo changes in Cargo.lock for the manifests as they are: offline, and nothing else moves.
const LOCK: &str = "was=$(mktemp) && cp rust/Cargo.lock \"$was\" && (cd rust && cargo metadata --offline --format-version 1 >/dev/null) || exit 1
echo '== Cargo.lock =='
diff -u --label a/rust/Cargo.lock --label b/rust/Cargo.lock \"$was\" rust/Cargo.lock
echo '== end ==' ";

/// A patch with what its Cargo.toml changes ask of Cargo.lock, written by cargo itself: the proof runs --locked, as the
/// landing engine does, and the author gets the whole change.
fn with_lock(patch: String, files: &Path, run: impl Fn(&Path, String, &[String]) -> Result<String, String>, canonical: impl Fn(&str) -> Result<String, String>) -> Result<String, String> {
    let touches = |name: &str| patch.lines().any(|l| l.starts_with("diff --git a/rust/") && l.ends_with(name));
    if !touches("/Cargo.toml") || touches("/Cargo.lock") {
        return Ok(patch);
    }
    let bare = files.join("no-lock.diff");
    crate::atomic_write(&bare, patch.as_bytes(), true).map_err(|e| e.to_string())?;
    let sha = fleetd_infra::crypto::sha256_hex(patch.as_bytes());
    let log = run(&bare, format!("lock-{}", &sha[..12]), &["bash".into(), "-c".into(), LOCK.into()])?;
    let lines: Vec<&str> = log.lines().skip_while(|l| *l != "== Cargo.lock ==").skip(1).take_while(|l| *l != "== end ==").collect();
    if lines.is_empty() {
        return Ok(patch);
    }
    canonical(&format!("{patch}diff --git a/rust/Cargo.lock b/rust/Cargo.lock\n{}\n", lines.join("\n")))
}

/// Cure one red, recording each stage on the trajectory `id`: context, step, the looks it asks for and a step
/// after each, checks, proof. A stop is read before each model request and before the proofs; a cure it held goes on from that step.
pub fn cure(red: &LandRed, id: &str, env: &CureEnv<'_>) -> Verdict {
    let home = env.home;
    // What is left of the time the author was promised, but for `keep` of it. The first call is the promise.
    let promised = std::cell::OnceCell::new();
    let left = |keep: u64| promised.get_or_init(|| (env.begin)()).saturating_sub(keep).saturating_sub(crate::now_secs());
    let repo = PathBuf::from(env.repo.trim());
    if env.repo.trim().is_empty() || !repo.is_dir() {
        return Verdict::Unready(format!("fire.repo names no checkout ({:?}), so the lane's tip cannot be read", env.repo));
    }
    let bridge = match &env.bridge {
        Ok(b) => b.clone(),
        Err(why) => return Verdict::Unready(why.clone()),
    };
    let door = match &env.door {
        Ok(door) => door,
        Err(why) => return Verdict::Unready(format!("fire.cure_model names no model to ask: {why}")),
    };
    if git(&repo, &["cat-file", "-e", &format!("{}^{{commit}}", red.tip)], &[]).is_err() {
        return Verdict::No(format!("the tip {} is not in {}, so nothing can be read or proven on it", red.tip, repo.display()));
    }
    let job = env.fab.job(&red.job).unwrap_or_default();
    let argv: Vec<String> = job
        .get("argv")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    // The reds alone, else the failing job's own command, on that tree alone and on it plus the patch.
    let narrow = reds_alone(red);
    let small = narrow.is_some();
    let what = if small { "the reds' own rerun" } else { "the failing job's own command" };
    let argv = narrow.unwrap_or(argv);
    if argv.is_empty() {
        return Verdict::No(format!("{} has no command that runs it alone, and Fab keeps no command for the failing job {:?}, so no patch can be proven", red.ids.join(", "), red.job));
    }
    // Twice red at this very tip is the tip's own red; else a change was judged on the tree it makes with main.
    let judged = if red.there { None } else { as_judged(red, &repo, &env.stores) };
    let place = if judged.is_some() { "the tree the engine judged" } else { "the lane's tip" };
    let red = judged.as_ref().unwrap_or(red);
    let log = env.fab.log(&red.job);
    let ctx = build_context(red, &repo, log.as_deref());
    let files = home.traj_dir(id).join("files");
    let _ = crate::ensure_dir_0700(&files);
    let _ = crate::atomic_write(&files.join("context.txt"), ctx.prompt.as_bytes(), true);
    note(home, id, "context", json!({"chars": ctx.prompt.len() + SYSTEM.len(), "files": ctx.files, "log_read": ctx.log_read, "merge_base": ctx.merge_base, "at": red.tip}));

    let hold = |at: &str, prompt: &str, (round, effort): (usize, usize), no: Option<&str>| {
        let stop = held(home, id)?;
        let _ = crate::atomic_write(&files.join("held.txt"), prompt.as_bytes(), true);
        note(home, id, HELD, json!({"at": at, "stop": stop, "no": no, "round": round, "effort": effort}));
        Some(Verdict::Held(stop))
    };
    let kept = |name: &str| fleetd_infra::fs::read_regular(&files.join(name)).ok().and_then(|b| String::from_utf8(b).ok());
    // Where a stop held this cure, when no request went out since: its answers are paid for and are not asked again.
    let resume = home.log_ledger(id).verify_and_read().ok()
        .and_then(|events| events.into_iter().rev().find(|e| e.kind == HELD || e.kind == REQUEST))
        .filter(|e| e.kind == HELD)
        .map(|e| e.payload);

    let mut prompt = ctx.prompt.clone();
    // What the model said when it last asked for a look, and every look it had: the same look again shows nothing new.
    let mut first: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    // What stays for the proof; once one ran, what that one took.
    let proof_s = std::cell::Cell::new(PROOF_S);
    let mut round = 1;
    // Many places of one cause are more to write than to think: at "low" three answers of nine went whole to thinking,
    // 60 to 130 s each, and the proof of a right patch ran out of time; at "none" it was right in 59 s.
    let mut effort = usize::from(ctx.many);
    let mut refused = false;
    // The form asked for: a diff, or edits once a diff did not apply.
    let mut by_edits = false;
    let mut longest = if ctx.many { LONG_ANSWER_TOKENS } else { MAX_ANSWER_TOKENS };
    let mut last = false;
    let mut looked = 0;
    let mut given = false;
    if let Some((asked, at)) = kept("held.txt").zip(resume) {
        prompt = asked;
        (round, effort) = (at["round"].as_u64().unwrap_or(1) as usize, at["effort"].as_u64().unwrap_or(0) as usize);
        first = at["no"].as_str().map(str::to_owned);
    }
    // A stop or a restart cut this cure after its answer: the patch is in hand, and Fab's keys name the same proofs.
    let mut in_hand = kept("patch.diff");
    loop {
        let (patch, reason) = if let Some(patch) = in_hand.take() { (patch, kept("reason.txt").unwrap_or_default()) } else { loop {
            if let Some(stopped) = hold(if first.is_some() { "look" } else { REQUEST }, &prompt, (round, effort), first.as_deref()) {
                return stopped;
            }
            // A look that cannot be answered leaves the last no standing, never a box's fault in its place.
            let kept = |why: String, first: &Option<String>| first.as_ref().map(|no| Verdict::No(format!("the model says no: {no} (no further look: {why})")));
            let most = match admit(home, id, &env.cfg, &door.model, &prompt, (round > 1, longest)) {
                Ok(most) => most,
                Err(refused) => {
                    let (Verdict::No(why) | Verdict::Unready(why)) = &refused else { return refused };
                    return kept(why.clone(), &first).unwrap_or(refused);
                }
            };
            let within = left(if last || refused { proof_s.get() } else { proof_s.get() + LAST_S });
            // With no more time than that it answers from what it thought before.
            let effort_now = if last && left(proof_s.get()) < LAST_S + LOOK_S { EFFORTS.len() - 1 } else { effort };
            if left(proof_s.get()) < 10 {
                let why = first.unwrap_or_else(|| "a restart cut it".into());
                return Verdict::No(format!("no patch in the time this cure has. Its last word: {why}"));
            }
            let answered = match step(&bridge, door, (&system(last, by_edits), &prompt), (most, within.max(10)), EFFORTS[effort_now], id) {
                Ok(a) => a,
                Err(why) => {
                    note(home, id, "step", json!({"failure": why}));
                    // A look's request ran into the time of the last ask: that one is made now.
                    if !(last || refused) && (LOOK_S..=LAST_S).contains(&left(proof_s.get())) {
                        last = true;
                        round += 1;
                        prompt.push_str(NO_LOOK);
                        first = first.or(Some("it had no answer yet".into()));
                        continue;
                    }
                    if left(proof_s.get()) < 10 {
                        return Verdict::No(format!("the model had no answer in the time this cure has. Its last word: {}", first.as_deref().unwrap_or("none")));
                    }
                    return kept(why.clone(), &first).unwrap_or_else(|| Verdict::Unready(format!("the model step failed: {why}")));
                }
            };
            let text = answered.get("answer").and_then(Value::as_str).unwrap_or_default().to_owned();
            let named = |what: &str| if round == 1 { format!("{what}.txt") } else { format!("{what}-{round}.txt") };
            let _ = crate::atomic_write(&files.join(named("answer")), text.as_bytes(), true);
            // `model` is the endpoint's own word for what answered (null when it named none), `asked` what the request named.
            note(home, id, "step", json!({
                "model": answered.get("model"), "asked": door.model, "prompt_tokens": answered.get("prompt_tokens"),
                "completion_tokens": answered.get("completion_tokens"), "ms": answered.get("ms"), "finish": answered.get("finish"),
                "effort": EFFORTS[effort_now],
            }));
            // The whole answer went to thinking (4 of the first 13 replays): it answers at the next effort, from where it had got to.
            if effort_now + 1 < EFFORTS.len() && text.trim().is_empty() && answered.get("finish").and_then(Value::as_str) == Some("length") {
                let thought = answered.get("thought").and_then(Value::as_str).unwrap_or_default();
                prompt.push_str(&format!("\n\nYou ran out of room while thinking. The end of your thinking was:\n{thought}\nAnswer now in one of the three forms."));
                effort += 1;
                round += 1;
                first = Some("its whole answer went to thinking".into());
                continue;
            }
            // Half a patch is none, whatever it reads as.
            if !refused && !text.trim().is_empty() && text.matches(FENCE).count() < 2 && left(proof_s.get()) >= LAST_S && answered.get("finish").and_then(Value::as_str) == Some("length") {
                refused = true;
                longest = LONG_ANSWER_TOKENS;
                round += 1;
                prompt.push_str("\n\nYour last answer was cut off: it was longer than an answer may be. Give the whole diff again, one line of context above and below each change, and one line saying why.");
                first = Some("its answer was longer than one may be".into());
                continue;
            }
            let (answer, unfit) = match of_edits(&repo, &red.tip, &text, &files) {
                Some(Ok(p)) => (Answer::Patch(p), None),
                Some(Err(why)) => (Answer::Patch(String::new()), Some(why)),
                None => (parse_answer(&text), None),
            };
            match answer {
                Answer::Patch(p) => {
                    let reason = prose(&text);
                    if let Some(why) = weakens_a_test(&p) {
                        let why = format!("the model's patch is refused: {why}. {reason}");
                        if refused || left(proof_s.get()) < LAST_S {
                            return Verdict::No(why);
                        }
                        refused = true;
                        prompt.push_str(&format!("\n\nYour last answer was:\n{text}\n{why}\nCure it without that. An assertion's line stays as it is; where it does not compile, only put in what is missing: a `None` more in the call, or after the struct's last field the new one with the empty value of its type (`0`, `false`, `None`, `vec![]`). If the assertion itself is wrong now, answer NO: and the reason."));
                        round += 1;
                        first = Some(why);
                        continue;
                    }
                    let whole = unfit.map_or_else(|| canonical_patch(&repo, &red.tip, &p, &files), Err);
                    match whole.and_then(|p| broken_json(&repo, &red.tip, &p, &files).map_or(Ok(p), Err)) {
                        Ok(p) => break (p, reason),
                        // Git's own words go back to the model once more, while there is time for an answer, with the lines it meant.
                        Err(why) => {
                            let why = format!("{why}. {reason}");
                            if refused || left(proof_s.get()) < LAST_S {
                                return Verdict::No(why);
                            }
                            refused = true;
                            let there = crate::cure_edits::true_lines(&p, &|path| text_at(&repo, &red.tip, path));
                            let ask = crate::cure_edits::ASK;
                            prompt.push_str(&format!("\n\nYour last answer was:\n{text}\nIt was not proven: {why}\nThe tip has these lines there (the number before each is no part of it):\n{there}{ask}"));
                            by_edits = true;
                            round += 1;
                            first = Some(why);
                        }
                    }
                }
                Answer::No(why, need) => {
                    let fresh: Vec<&String> = need.iter().filter(|n| !seen.contains(n)).take(4).collect();
                    // The files the last ask still names are given, once, while there is time to read them.
                    let give = last && !given && !fresh.is_empty() && left(proof_s.get()) >= LAST_S + LOOK_S;
                    given |= give;
                    if !give && (last || fresh.is_empty() || left(proof_s.get()) < LAST_S + LOOK_S) {
                        // Asking for a look is no answer to an author: with no look left it says what it has, once.
                        if need.is_empty() || last || left(proof_s.get()) < LOOK_S {
                            return Verdict::No(format!("the model says no: {why}"));
                        }
                        last = true;
                        round += 1;
                        prompt.push_str(NO_LOOK);
                        first = Some(why);
                        continue;
                    }
                    let shown = looks(&repo, &red.tip, &ctx, &fresh);
                    looked += 1;
                    last |= looked >= LOOKS;
                    prompt.push_str(&format!("\n\nYou asked to look at {}. At the tip:\n{shown}", fresh.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(", ")));
                    if give {
                        prompt.push_str(NO_LOOK);
                    } else if last {
                        // What nearly every cure needs, asked for or not: where the red is, and what the change did.
                        let own = looks(&repo, &red.tip, &ctx, &ctx.places.iter().collect::<Vec<_>>());
                        let did = lane_diff(&repo, &ctx.merge_base, &red.tip, &ctx.near, LOOK_CHARS);
                        prompt.push_str(&format!("The places the reds name:\n{own}The change, nearest the red first:\n{did}{NO_LOOK}"));
                    } else {
                        prompt.push_str("Answer with the diff, another need_files: line, or NO: and the reason.");
                    }
                    round += 1;
                    let _ = crate::atomic_write(&files.join(format!("context-{round}.txt")), prompt.as_bytes(), true);
                    note(home, id, "look", json!({"asked": fresh, "chars": prompt.len() + SYSTEM.len()}));
                    seen.extend(fresh.into_iter().cloned());
                    first = Some(why);
                }
                Answer::Neither(said) => {
                    let why = format!("the model answered neither a patch nor a no: {said}");
                    if refused || left(proof_s.get()) < LAST_S {
                        return Verdict::No(why);
                    }
                    refused = true;
                    round += 1;
                    let how = if text.contains("@@ ") {
                        "It names no file. Give the same diff in one fenced block, its first lines --- a/PATH and +++ b/PATH with the file's path from the repository's root, then the hunks."
                    } else {
                        "Answer in one of them."
                    };
                    prompt.push_str(&format!("\n\nYour last answer was in none of the three forms:\n{}\n{how}", cap(&text, 4000)));
                    first = Some(why);
                }
            }
        } };
        if let Some(why) = weakens_a_test(&patch) {
            return Verdict::No(format!("the model's patch is refused: {why}"));
        }
        // A written patch is worth more time than its answer had.
        let wait = || Duration::from_secs(promised.get_or_init(|| (env.begin)()).saturating_add(LATE_S - 5).saturating_sub(crate::now_secs()));
        let prove = |ask: &ProofAsk<'_>| or_late(left(0), env.late, || env.fab.prove(ask));
        let patch = match with_lock(patch, &files, |patch, key, argv| {
            let lock_wait = Duration::from_secs(left(5));
            if lock_wait.is_zero() {
                return Err("its cure's time is over before cargo could update Cargo.lock".into());
            }
            let ask = ProofAsk { repo: &repo, tip: &red.tip, patch: Some(patch), key: format!("fire-{id}-{key}"), argv, since: red.at, small: true, wait: lock_wait };
            let ran = env.fab.prove(&ask);
            note(home, id, "lock", json!({"job": ran.job, "exit": ran.exit, "said": ran.said}));
            let log = env.fab.log(&ran.job).unwrap_or_default();
            if ran.exit == Some(0) { Ok(log) } else { Err(format!("Fab job {}: {}", ran.job, failures(&log, &[]).first().map_or(ran.said, |f| f.text.clone()))) }
        }, |patch| canonical_patch(&repo, &red.tip, patch, &files)) {
            Ok(patch) => patch,
            Err(why) => return Verdict::No(format!("the patch changes a Cargo.toml and cargo wrote no Cargo.lock for it: {why}. {reason}")),
        };
        let patch_file = files.join("patch.diff");
        let _ = crate::atomic_write(&files.join("reason.txt"), reason.as_bytes(), true);
        if let Err(e) = crate::atomic_write(&patch_file, patch.as_bytes(), true) {
            return Verdict::Unready(format!("the patch did not write: {e}"));
        }
        if let Some(stopped) = hold("proof", &prompt, (round, effort), None) {
            return stopped;
        }
        if (env.over)() {
            return Verdict::No(TOO_LATE.into());
        }
        // The patch on the tip, then on main as it is now: that is what its author lands.
        let on_tip = match patched(&repo, &red.tip, &patch_file, &files).and_then(|tree| made(&repo, &tree, &red.tip)) {
            Ok(commit) => commit,
            Err(why) => return Verdict::Unready(format!("the patch made no commit: {why}")),
        };
        let (stands, on) = match on_main(red, judged.is_some(), (&repo, &on_tip), (env.main)(), OsStr::new("git")) {
            Ok(Some(there)) => there,
            Ok(None) => (on_tip, String::new()),
            Err(why) => return Verdict::No(format!("main moved: {why}. The patch fits the tip it was made on and is UNPROVEN: {}. {reason}", patch_file.display())),
        };
        let with = if on.is_empty() { "the tip plus the patch".to_owned() } else { format!("{on} with your change and the patch") };
        let types = judged.is_some() && !red.ids.is_empty() && red.ids.iter().all(|i| i.starts_with("types:"));
        let says = |it: fn(&str) -> bool| log.as_deref().is_some_and(|l| l.lines().any(it));
        let sure = types && says(short_error);
        let beyond = types && !sure && says(|l| l.trim_start().starts_with("Finished `"));
        let argv = log.as_deref().filter(|_| sure).and_then(|log| compiled_alone(red, log, &patch)).unwrap_or_else(|| argv.clone());
        // What the change itself is for: its own tests run beside the reds, and a patch that takes that back turns them.
        let own = if small && !types { crate::cure_beside::own_tests(&repo, red, &patch) } else { Vec::new() };
        let with_own = |ids: Vec<String>| reds_alone(&LandRed { ids, ..red.clone() }).filter(|_| !own.is_empty());
        let argv_cured = with_own([&red.ids[..], &own].concat()).unwrap_or_else(|| argv.clone());
        let sha = fleetd_infra::crypto::sha256_hex(patch.as_bytes());
        // A key names one payload for ever, so it holds what is run: a cure begun again by a newer release asks another thing.
        let asked = fleetd_infra::crypto::sha256_hex(format!("{}\n{}", red.tip, argv_cured.join("\n")).as_bytes());
        let key = |what: &str| format!("fire-{id}-{what}-{}", &asked[..8]);
        let begun = crate::now_secs();
        let room = |commit: &str| {
            let asked = crate::now_secs();
            let said = in_a_room(red, &repo, commit, env, left(5));
            note(home, id, "room", json!({"s": crate::now_secs().saturating_sub(asked), "patched": commit != red.tip, "said": said.as_ref().map_or_else(Clone::clone, |p| p.said.clone())}));
            said
        };
        let roomed = ((sure || beyond) && env.rooms && !wait().is_zero()).then(|| room(&stands));
        // Green there with the patch says something only if the same is red there without it.
        let alone_there = roomed.as_ref().filter(|r| beyond && r.as_ref().is_ok_and(|r| r.exit == Some(0))).map(|_| room(&red.tip));
        let unproven = |why: Option<&String>| Proved { said: format!("what failed is not Rust, so only the landing engine can run it again: {}", why.map_or("it is not asked here", String::as_str)), ..Proved::default() };
        let missed = beyond.then(|| unproven(roomed.as_ref().and_then(|r| r.as_ref().err())));
        let roomed = roomed.and_then(Result::ok).or(missed);
        let proof_wait = wait();
        let alone = ProofAsk { repo: &repo, tip: &red.tip, patch: None, key: key("red"), argv: &argv, since: red.at, small, wait: proof_wait };
        // With main known the commit holds the patch, and is in the proof's name; else Fab lays the patch on the tip.
        let named = if on.is_empty() { &sha[..12] } else { &stands[..12] };
        let cured = ProofAsk { repo: &repo, tip: if on.is_empty() { &red.tip } else { &stands }, patch: on.is_empty().then_some(patch_file.as_path()), key: key(&format!("cure-{named}")), argv: &argv_cured, since: red.at, small, wait: proof_wait };
        let (red_run, mut cure_run) = if roomed.is_none() && proof_wait.is_zero() {
            let expired = || Proved { said: "its cure's time is over before the proof started".into(), ..Proved::default() };
            (expired(), expired())
        } else {
            or_late(left(0), env.late, || std::thread::scope(|s| {
                let a = s.spawn(|| fleetd_infra::dutyio::fold("fire-cure-prove-alone", || match (red.there, sure || beyond) {
                    (true, _) => Proved { job: red.job.clone(), exit: Some(1), said: "the landing engine's own runs of this head".into() },
                    _ if alone_there.is_some() => alone_there.clone().map(|r| r.unwrap_or_else(|why| unproven(Some(&why)))).unwrap_or_default(),
                    (_, true) => Proved { job: red.job.clone(), exit: Some(1), said: "the engine's own run of this tree".into() },
                    _ => env.fab.prove(&alone),
                }));
                let b = s.spawn(|| fleetd_infra::dutyio::fold("fire-cure-prove-cured", || roomed.clone().unwrap_or_else(|| env.fab.prove(&cured))));
                (a.join().unwrap_or_default(), b.join().unwrap_or_default())
            }))
        };
        // Only tests of the change are red with the patch: it is the patch's doing where they are green without it.
        let (mut lost, mut all): (Vec<String>, String) = Default::default();
        if !own.is_empty() && cure_run.exit.is_some_and(|c| c != 0) {
            let log = env.fab.log(&cure_run.job).unwrap_or_default(); // fail-open-allow: with no red named the run stands as it is, red
            let red_now = crate::cure_beside::failed_in(&log);
            let of = |ids: &[String]| ids.iter().filter(|id| red_now.contains(crate::cure_beside::name_of(id))).cloned().collect::<Vec<_>>();
            lost = if of(&red.ids).is_empty() { of(&own) } else { Vec::new() };
            if let Some(theirs) = with_own(lost.clone()).filter(|_| !lost.is_empty() && !wait().is_zero()) {
                let tells = |run: &Proved| run.exit.is_some();
                let before = prove(&ProofAsk { repo: &repo, tip: &red.tip, patch: None, key: key(&format!("own-{}", &fleetd_infra::crypto::sha256_hex(theirs.join("\n").as_bytes())[..8])), argv: &theirs, since: red.at, small, wait: wait() });
                let log = env.fab.log(&before.job).unwrap_or_default(); // fail-open-allow: as above
                let had = crate::cure_beside::failed_in(&log);
                lost.retain(|id| tells(&before) && !had.contains(crate::cure_beside::name_of(id)));
                // All of it was red before: then the reds are asked alone, and that run's own exit is the answer. That a red is not
                // among the failed names says nothing: its crate may not compile with the patch, or the run ended before its list.
                if lost.is_empty() && tells(&before) && !wait().is_zero() {
                    all = std::mem::take(&mut cure_run.job);
                    cure_run = prove(&ProofAsk { argv: &argv, key: key(&format!("reds-{named}")), wait: wait(), ..cured });
                }
            } else {
                lost.clear();
            }
        }
        note(home, id, "proof", json!({
            "beside": own, "lost": lost, "all": all,
            "on": on,
            "tip_alone": {"job": red_run.job, "exit": red_run.exit, "said": red_run.said},
            "with_patch": {"job": cure_run.job, "exit": cure_run.exit, "said": cure_run.said},
        }));
        let green = red_run.exit.is_some_and(|c| c != 0) && cure_run.exit == Some(0);
        let once = || home.log_ledger(id).verify_and_read().is_ok_and(|events| !events.iter().any(|e| e.kind == AGAIN));
        proof_s.set((2 * crate::now_secs().saturating_sub(begun) + 10).min(PROOF_S));
        if red_run.exit.is_some_and(|c| c != 0) && cure_run.exit.is_some_and(|c| c != 0) && left(proof_s.get()) >= LAST_S && once() {
            if let Some(log) = env.fab.log(&cure_run.job) {
                let _ = std::fs::remove_file(&patch_file);
                let _ = crate::atomic_write(&files.join("patch-1.diff"), patch.as_bytes(), true);
                let says = proof_says(red, &repo, &ctx, (&patch, &stands), &log);
                prompt.push_str(&format!(
                    "\n\nYour patch, on the tip:\n{FENCE}diff\n{patch}{FENCE}\n{} That run says:\n{says}\n\
                 If the first cause is gone and this is the next one, keep your patch and add what is missing. Answer now with the whole diff against the tip, which does not hold your patch, or with NO: and the reason.",
                    if lost.is_empty() { format!("The reds ran on {with}, and they are still red.") } else { format!("On {with} these are red now, which the change behind the red brought or edited: {}. The patch takes back what the change is for: cure the red and leave that.", lost.join(", ")) }
                ));
                note(home, id, AGAIN, json!({"job": cure_run.job, "chars": prompt.len() + SYSTEM.len()}));
                round += 1;
                let _ = crate::atomic_write(&files.join(format!("context-{round}.txt")), prompt.as_bytes(), true);
                first = Some(format!("its patch left the reds red ({}). {reason}", run_name(&cure_run.job)));
                (refused, by_edits, last, given, looked, longest) = (false, false, true, false, LOOKS, LONG_ANSWER_TOKENS);
                continue;
            }
        }
        return match (red_run.exit, cure_run.exit) {
            (Some(0), _) => Verdict::No(format!(
                "the red does not reproduce: {what} exits 0 on {place} alone ({}), so it is {}; re-cut onto main and queue again",
                run_name(&red_run.job),
                if judged.is_some() { "a flake or the node's" } else { "the merge's red or a flake" }
            )),
            (_, None) => Verdict::No(format!(
                "a patch was written, but its proof gave no verdict in the time this cure has ({}: {}), so it is UNPROVEN: {}. {reason}",
                run_name(&cure_run.job), cure_run.said, patch_file.display()
            )),
            (None, _) => Verdict::No(format!("the tip-alone run gave no verdict ({}: {})", run_name(&red_run.job), red_run.said)),
            _ if green => Verdict::Patch {
                patch,
                job: cure_run.job,
                red_job: red_run.job,
                on,
            },
            (_, Some(_)) if !lost.is_empty() => Verdict::No(format!(
                "the model's patch takes back what the change behind it is for: {} went red on {with} ({}), and is green without the patch. {reason}",
                lost.join(", "), run_name(&cure_run.job)
            )),
            (_, Some(exit)) => Verdict::No(format!(
                "the model's patch did not turn the red green: {what} exits {exit} on {with} ({}; the tip alone was red in {}).{} {reason}",
                run_name(&cure_run.job),
                run_name(&red_run.job),
                if on.is_empty() { "" } else { " Something main has now may be what is red there: the patch was not run on your tip alone." }
            )),
        };
    }
}

/// The red a row to its author is about: its lane, its tip and what was red.
fn for_red(red: &LandRed) -> String {
    let tip: String = red.tip.chars().take(12).collect();
    let reds = red.ids.iter().take(4).cloned().collect::<Vec<_>>().join(", ");
    if crate::resident::early(red) {
        return format!("a red of main at {tip} ({reds})");
    }
    format!("your red on {} at {tip} ({reds})", red.lane)
}

/// The first word to a red's author, before the model is asked. It holds nobody: the author's own cure comes in as ever.
pub(crate) fn begun_text(red: &LandRed, by: u64) -> String {
    format!("[FYI] cure-a-red: a cure is being tried for {}. Its answer, a patch or a no, comes by {}. Do other work until then; if you see the cure yourself, make it now, nothing waits for this one.", for_red(red), clock_of(by))
}

/// The word to its author at the time his answer was due, where the patch is written and its proof still runs.
pub(crate) fn late_text(red: &LandRed, patch_path: &Path, by: u64) -> String {
    format!("[FYI] cure-a-red: a patch for {} is written, and its proof still runs: {}. It is UNPROVEN until you hear its end, by {} at the latest. If you have your own cure by now, enter that.", for_red(red), patch_path.display(), clock_of(by))
}

/// A time as its reader's clock shows it.
pub(crate) fn clock_of(by: u64) -> String {
    let by = i64::try_from(by).unwrap_or_default();
    fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").map_or_else(|_| format!("{} UTC", fleetd_infra::time::Zone::utc().clock_12h(by)), |z| format!("{} PT", z.clock_12h(by)))
}

/// How a patch comes in. The engine brings a change that went out back whole when its own branch is entered again; a new lane
/// from main, or main merged first, brings only what is new, and no test says that the rest is missing.
fn way_in(red: &LandRed, patch_path: &Path) -> String {
    let apply = format!("git apply {}", patch_path.display());
    if crate::resident::early(red) {
        return format!("no change is named for this red yet; the author of the one that will be hears it then. To mend main now: a new lane from main, {apply}, commit, fleet land enter.");
    }
    match red.lane.strip_prefix(crate::resident::OUT) {
        // Of several landings from one branch the later ones are named with ~2, ~3.
        Some(change) => format!(
            "your whole change went out of main for this red.\nBranch: {}\nCommit this patch there ({apply}); do not start a new lane, do not merge main.\nThen fleet land enter there: it brings your whole change back.",
            change.split('~').next().unwrap_or(change)
        ),
        None => format!("merge main, apply it on your lane ({apply}) and queue again."),
    }
}

/// The one row the author is told: the proven patch with both jobs, which rings, or the plain no, which does not. An unready
/// box tells nobody.
pub fn verdict_text(red: &LandRed, verdict: &Verdict, patch_path: &Path) -> Option<String> {
    let about = for_red(red);
    let in_room = matches!(verdict, Verdict::Patch { job, .. } if job.starts_with('/'));
    let on = match verdict {
        Verdict::Patch { on, .. } if !on.is_empty() && crate::resident::early(red) => format!("{on} with this patch"),
        Verdict::Patch { on, .. } if !on.is_empty() => format!("{on} with your change and this patch"),
        _ => "the tip plus this patch".to_owned(),
    };
    let proven = if in_room && crate::resident::early(red) {
        "main as it is now with this patch passes the check that every change has on its way in".to_owned()
    } else if in_room {
        "your change with this patch, on main as it is now, passes the check that every change has on its way in".to_owned()
    } else if !red.ids.is_empty() && red.ids.iter().all(|i| i.starts_with("types:")) {
        format!("on {on} what did not compile does so with all its tests, and so do the parts this patch touches; the others the door asks as you enter")
    } else {
        format!("the reds' own rerun, or the failing job's own command: your reds are gone on {on}")
    };
    match verdict {
        // [ACT], and the patch's place first: a service's [FYI] row rings no seat, and a ring shows the first words alone.
        Verdict::Patch { patch, job, red_job, .. } => Some(format!(
            "[ACT] @{} cure-a-red: git apply {} cures {about}: a patch proven by {} ({proven}; the tip alone was red in {red_job}). It lands nothing: {}\n{FENCE}diff\n{}{FENCE}",
            red.seat, patch_path.display(),
            run_name(job),
            way_in(red, patch_path),
            cap(patch, 6000)
        )),
        Verdict::No(why) => Some(format!("[FYI] cure-a-red: no patch for {about}: {why}")),
        Verdict::Unready(_) | Verdict::Held(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_that_does_not_compile_is_proven_by_it_and_by_what_the_patch_touches() {
        let ids = ["console", "front", "hooks", "tasks"].map(|p| format!("types:rust/crates/fleetd-{p}")).to_vec();
        let red = LandRed { lane: "lane/x".into(), tip: "t".into(), ids, ..Default::default() };
        let log = "crates/fleetd-console/src/a.rs:274:22: error[E0063]: missing field\nerror: could not compile `fleetd-console` (lib) due to 1 previous error\nerror: could not compile `fleetd-console` (lib test) due to 1 previous error\n";
        let asked = |log: &str, paths: &[&str]| compiled_alone(&red, log, &paths.iter().map(|p| format!("diff --git a/{p} b/{p}\n")).collect::<String>()).map(|a| a[2].clone());
        assert!(asked(log, &["rust/crates/fleetd-console/src/a.rs"]).unwrap().contains("cargo check --locked --all-targets -p fleetd-console )"));
        assert!(asked(log, &["rust/crates/fleetd-tasks/src/union.rs"]).unwrap().contains("--all-targets -p fleetd-console -p fleetd-tasks )"), "what the patch changes compiles too");
        assert_eq!(asked(log, &["rust/crates/fleetd-console/src/a.rs", "rust/Cargo.lock"]), None, "a manifest reaches every part");
        assert_eq!(asked("crates/fleetd-console/src/a.rs:1:1: error: no", &["rust/crates/fleetd-console/src/a.rs"]), None, "no part is named: all of them");
    }

    #[test]
    fn failure_lines_keep_the_fail_block_and_drop_the_passes() {
        let log = "PASS a\nPASS b\nFAIL leak: 1 finding(s)\n  HOST_PATH x.rs:3: a host path\n".to_owned() + &"PASS z\n".repeat(40);
        let got = shown(&failures(&log, &[]), &log);
        assert!(got.contains("FAIL leak") && got.contains("HOST_PATH x.rs:3"), "{got}");
        assert!(got.matches("PASS z").count() < 15, "the passes past the block are dropped: {got}");
    }

    #[test]
    fn all_remove_and_strays_handle_new_files_empty_patches_and_huge_lines() {
        assert!(!all_remove(""), "empty patch has no hunks");
        assert!(!all_remove("diff --git a/a b/a\nold mode 100644\nnew mode 100755\n"), "mode-only patch has no hunks");
        // Add-only hunk in file 1 followed by a quoted-path file 2 that removes a line:
        // file 2's `--- "a/..."` header must NOT count as a removed line of file 1's hunk.
        let add_then_quoted = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,3 @@\n line1\n+added\n line2\ndiff --git \"a/src/b c.rs\" \"b/src/b c.rs\"\n--- \"a/src/b c.rs\"\n+++ \"b/src/b c.rs\"\n@@ -1,2 +1,2 @@\n-old\n+new\n keep\n";
        assert!(!all_remove(add_then_quoted), "add-only hunk before quoted file header must not satisfy all_remove");
        // Removing a literal `-- comment` line inside a hunk produces `--- comment`, which IS a real removal.
        let removes_dash_comment = "diff --git a/src/a.sql b/src/a.sql\n--- a/src/a.sql\n+++ b/src/a.sql\n@@ -1,2 +1,1 @@\n--- old comment\n SELECT 1;\n";
        assert!(all_remove(removes_dash_comment), "removing a `-- comment` line is a real removal");

        // Multi-file patch: edited file at line 200 + new file (`--- /dev/null`).
        // The new file's `@@ -0,0` hunk must NOT be attributed to the previous file `src/a.rs`.
        let asked_edit_then_new = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -200,3 +200,3 @@\n x\n-y\n+z\ndiff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn f() {}\n";
        let out_strayed = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -10,3 +10,3 @@\n x\n-y\n+z\ndiff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn f() {}\n";
        assert_eq!(
            strays(asked_edit_then_new, out_strayed),
            Some(("src/a.rs".to_owned(), 10)),
            "a new file after src/a.rs must not mask a strayed hunk in src/a.rs"
        );

        // Opposite order: model emits new file before src/a.rs, git diff sorts src/a.rs before src/new.rs.
        let asked_new_then_edit = "diff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+fn f() {}\ndiff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -200,3 +200,3 @@\n x\n-y\n+z\n";
        assert_eq!(
            strays(asked_new_then_edit, asked_edit_then_new),
            None,
            "a valid multi-file patch with new file before edited file must not be falsely flagged as stray"
        );

        // Huge line number in asked diff must not overflow/panic.
        let huge = format!("--- a/src/a.rs\n+++ b/src/a.rs\n@@ -{},1 +1,1 @@\n-x\n+y\n", usize::MAX);
        let normal = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,1 @@\n-x\n+y\n";
        assert_eq!(strays(&huge, normal), Some(("src/a.rs".to_owned(), 1)));
    }

    /// A red main itself has: its change is in, and only the patch has to fit what main is now.
    #[test]
    fn a_patch_main_no_longer_takes_is_said_and_one_it_takes_stands_on_it() {
        let dir = std::env::temp_dir().join(format!("fire_cure_on_main_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"], &[]).unwrap();
        let commit = |file: &str, body: &str, from: &str| {
            if !from.is_empty() { git(&dir, &["checkout", "-q", "--detach", from], &[]).unwrap(); }
            std::fs::write(dir.join(file), body).unwrap();
            git(&dir, &["add", "-A"], &[]).unwrap();
            git(&dir, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", body], &[]).unwrap();
            git(&dir, &["rev-parse", "HEAD"], &[]).unwrap().trim().to_owned()
        };
        let tip = commit("a.txt", "answer=41\n", "");
        let patch = commit("a.txt", "answer=42\n", &tip);
        let red = LandRed { lane: "main: broken by lane/x".into(), tip: tip.clone(), ids: vec!["t".into()], ..Default::default() };
        let on = |head: &str| on_main(&red, false, (&dir, &patch), Some((dir.clone(), head.to_owned())), OsStr::new("git"));
        let (stands, at) = on(&commit("b.txt", "beside\n", &tip)).unwrap().unwrap();
        assert!(["a.txt", "b.txt"].iter().all(|f| git(&dir, &["show", &format!("{stands}:{f}")], &[]).is_ok_and(|t| t == "answer=42\n" || t == "beside\n")) && at.starts_with("main at "));
        let why = on(&commit("a.txt", "answer=40\n", &tip)).unwrap_err();
        assert!(why.contains("no longer takes the patch") && why.contains("(a.txt)"), "{why}");
        assert_eq!(on(&"0".repeat(40)), Ok(None), "a main that is not here says nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn still_fits_on_a_git_that_refuses_the_merge_base_flag() {
        let dir = std::env::temp_dir().join(format!("fc_oldgit_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"], &[]).unwrap();
        let commit = |from: &str, file: &str, body: &str| {
            if !from.is_empty() { git(&repo, &["checkout", "-q", "--detach", from], &[]).unwrap(); }
            std::fs::write(repo.join(file), body).unwrap();
            git(&repo, &["add", "-A"], &[]).unwrap();
            git(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "c"], &[]).unwrap();
            git(&repo, &["rev-parse", "HEAD"], &[]).unwrap().trim().to_owned()
        };
        let base = commit("", "a.txt", "answer=41\n");
        let base = commit(&base, "b.txt", "keep\n");
        let tip = commit(&base, "a.txt", "answer=42\n");
        let head = commit(&base, "b.txt", "main\n");
        let stale = dir.join("stale.diff");
        std::fs::write(&stale, "diff --git a/b.txt b/b.txt\n--- a/b.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-keep\n+keep2\n").unwrap();
        let red = LandRed { lane: "lane/x".into(), tip, base, ..Default::default() };
        let fake = crate::oldgit::refusing(&dir, &["merge-base"]);
        assert!(!still_fits(&red, &repo, &stale, &dir, Some((repo.clone(), head)), fake.as_os_str()), "a stale patch does not fit on the old git");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn proof_says_does_not_attribute_deleted_file_hunk_to_previous_file() {
        let dir = std::env::temp_dir().join(format!("fire_cure_proof_says_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let a_body: String = (1..=80).map(|k| if k == 1 { "TOP_OF_A_SENTINEL\n".to_owned() } else if k == 70 { "bottom=old\n".to_owned() } else { format!("line {k}\n") }).collect();
        std::fs::write(repo.join("src/a.rs"), a_body).unwrap();
        std::fs::write(repo.join("src/b.rs"), "delete_me\n").unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["config", "user.email", "t@e"], &["config", "user.name", "t"], &["add", "-A"], &["commit", "-q", "-m", "init"]] {
            assert!(git(&repo, args, &[]).is_ok(), "{args:?}");
        }
        let tip = git(&repo, &["rev-parse", "HEAD"], &[]).unwrap().trim().to_owned();
        let patch = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -69,3 +69,3 @@\n line 69\n-bottom=old\n+bottom=new\n line 71\ndiff --git a/src/b.rs b/src/b.rs\ndeleted file mode 100644\n--- a/src/b.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-delete_me\n";
        let patch_path = dir.join("patch-1.diff");
        std::fs::write(&patch_path, patch).unwrap();
        let red = LandRed { lane: "lane/t".into(), seat: "s".into(), tip: tip.clone(), base: tip.clone(), job: "job_000000000000000000000000".into(), ids: vec!["t".into()], ..Default::default() };
        let with = patched(&repo, &tip, &patch_path, &dir).unwrap();
        let ctx = Context {
            prompt: String::new(),
            files: vec![],
            log_read: false,
            merge_base: tip,
            changed: vec![],
            near: vec![],
            places: vec![],
            names: vec![],
            many: false,
        };
        let says = proof_says(&red, &repo, &ctx, (patch, &with), "FAIL check: boom\n");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(says.contains("bottom=new"), "edited hunk in src/a.rs should be shown: {says}");
        assert_eq!(
            says.matches("--- src/a.rs at the tip ---").count(),
            1,
            "deleted file src/b.rs (`+++ /dev/null`) must not attribute its hunk to src/a.rs: {says}"
        );
    }
}
