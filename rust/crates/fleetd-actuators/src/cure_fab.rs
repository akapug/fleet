
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const BRIDGE_MJS: &str = include_str!("fire_bridge.mjs");

/// One red the cure reads: main's own, or that of a change the landing engine refused or took out again (resident.rs `reds_in`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The least core speed of a second run beside it (fire.proof_fast_speed); empty: one run, where Fab puts it.
    pub fast: &'a str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proved {
    pub job: String,
    pub exit: Option<i32>,
    pub said: String,
    pub ended_unsure: bool,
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
pub(crate) const PROOF_S: u64 = 140;
/// The least a request is sent for.
pub(crate) const LOOK_S: u64 = 30;
pub(crate) const LAST_S: u64 = 90;
/// The last ask. The looks a cure has.
pub(crate) const LOOKS: usize = 2;
pub(crate) const NO_LOOK: &str = "\n\nNo look is left. From what you saw, answer now with the diff, or with NO: and the cause you found, naming the file and line.";
/// How long a proof may run, the same for each: the ask under one key must be one ask. With the minutes left in it
/// the second ask of a proof, after the front began anew or a red proof, was refused as another payload and a
/// written patch went unproven. Who waits no longer ends the job by hand.
pub(crate) const REDS_WALL_MIN: u64 = (ANSWER_S + LATE_S) / 60;

pub(crate) fn run_bounded(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> Result<fleetd_infra::child::Bounded, String> {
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

const FAST_START_S: u64 = 45;

fn stop(fab: &std::ffi::OsStr, job: &str, why: &str) {
    let _ = run_bounded(Command::new(fab).args(["job", "cancel", job, "--reason", why]), None, Duration::from_secs(20), 1 << 20);
}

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
        let first = match self.submitted(fab, ask, until, false) {
            Ok(job) => job,
            Err(no) => return no,
        };
        // A second run that is not taken costs nothing: the first goes on as if it had not been asked.
        let second = Some(ask.fast).filter(|f| !f.is_empty()).and_then(|_| self.submitted(fab, ask, until, true).ok());
        match second {
            Some(second) => self.first_of(fab, &first, &second, until),
            None => self.followed(fab, &first, until),
        }
    }

    /// The two runs of one proof: what comes to an end first is its answer, and the other is stopped. The first stands where Fab puts
    /// every job, so an answer never comes later than from it alone; the second takes a fast box or none.
    fn first_of(&self, fab: &std::ffi::OsStr, first: &str, second: &str, until: std::time::Instant) -> Proved {
        let (tell, ended) = std::sync::mpsc::channel::<(usize, Proved)>();
        let node = |job: &str| self.job_with(fab, job).and_then(|rec| rec["node"].as_str().map(str::to_owned));
        std::thread::scope(|s| {
            let other = tell.clone();
            s.spawn(move || tell.send((0, self.followed(fab, first, until))));
            s.spawn(move || {
                let _ = run_bounded(Command::new(fab).args(["job", "wait", second, "--timeout", &FAST_START_S.to_string()]), None, Duration::from_secs(FAST_START_S + 15), 1 << 20);
                // A box of its own by now, or it only takes room.
                let went = match node(second) {
                    Some(at) if node(first).as_deref() != Some(&at) => self.followed(fab, second, until),
                    _ => {
                        stop(fab, second, "no fast box took it in time");
                        Proved::default()
                    }
                };
                other.send((1, went))
            });
            let mut none = Proved::default();
            for (nth, went) in ended.iter().take(2) {
                if went.exit.is_some() {
                    let left = [second, first][nth];
                    stop(fab, left, "the other run of this proof came to its end first");
                    return Proved { said: format!("{}, before {left}{}", went.said, if nth == 1 { " (fast box)" } else { "" }), ..went };
                }
                if nth == 0 {
                    none = went;
                }
            }
            none
        })
    }

    /// The job of one ask, or what stood against it. fast: the run that takes a box of ask.fast or more.
    fn submitted(&self, fab: &std::ffi::OsStr, ask: &ProofAsk<'_>, until: std::time::Instant, fast: bool) -> Result<String, Proved> {
        let key = if fast { format!("{}-fast", ask.key) } else { ask.key.clone() };
        let mut cmd = Command::new(fab);
        cmd.arg("test").arg("--repo").arg(ask.repo).args(["--ref", ask.tip, "--key", &key, "--detach", "--compiler-use", "rust", "--wall-min", &REDS_WALL_MIN.to_string()]);
        cmd.args(asks_of(ask));
        if fast {
            // It is not the newer push of the first run's branch, which would stop that one.
            cmd.args(["--min-core-speed", ask.fast, "--no-supersede"]);
        }
        if let Some(patch) = ask.patch {
            cmd.arg("--patch").arg(patch);
        }
        cmd.arg("--").args(ask.argv).current_dir(ask.repo);
        let submit_left = until.saturating_duration_since(std::time::Instant::now()).max(Duration::from_secs(1));
        let submitted = match run_bounded(&mut cmd, None, submit_left, 1 << 20) {
            Ok(got) => got,
            Err(e) => return Err(Proved { said: format!("fab test did not start: {e}"), ..Proved::default() }),
        };
        let text = format!("{}{}", submitted.out_text(), submitted.err_text());
        job_id_in(&text).ok_or_else(|| Proved { said: format!("fab test answered no job: {}", last_line(&text)), ..Proved::default() })
    }

    /// Followed to its end (`fab job wait`); the verdict is the record's own exit, not the client's.
    fn followed(&self, fab: &std::ffi::OsStr, job: &str, until: std::time::Instant) -> Proved {
        let job = job.to_owned();
        let wait_left = until.saturating_duration_since(std::time::Instant::now());
        if !wait_left.is_zero() {
            let _ = run_bounded(Command::new(fab).args(["job", "wait", &job]), None, wait_left, 1 << 20);
        }
        let cancel = |job: &str| stop(fab, job, "its cure's time is over");
        match self.job_with(fab, &job) {
            Some(rec) => {
                let (state, exit) = job_exit(&rec);
                if !is_terminal_job_state(&state) {
                    cancel(&job);
                }
                let ended_unsure = state == "FAILED" && rec.get("failure_class").and_then(Value::as_str) == Some("infra");
                Proved { job, exit, said: state, ended_unsure }
            }
            None => {
                cancel(&job);
                Proved { job, exit: None, said: "its record did not read after the wait".into(), ended_unsure: false }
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
/// own class, never before a land. The ask is 3:6, not 1:6: on node-a `job_89976d4375bc7f8c5fe8c718` asked 1 core
/// for 17 crates and took 915 s for 820 s of processor time, while the others of that day asked 1 to 6 cores and
/// took 63 to 605 s. The floor is the whole build, not the test.
fn asks_of(ask: &ProofAsk<'_>) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    if ask.small {
        words.extend(["--cores", "3:6", "--memory-gb", "7"].map(str::to_owned));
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

pub(crate) fn last_line(text: &str) -> String {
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

