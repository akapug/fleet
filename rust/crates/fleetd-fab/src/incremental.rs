//! `job.incremental`: which jobs compile the project's own crates incrementally, so a second run after a small edit does
//! not cost like the first. Cargo keeps an incremental build of a crate beside its plain one and reuses neither for the
//! other, so a job that changes mode compiles the project's crates once more; outside crates are never incremental, and
//! their compile cache is asked as before.
//!
//! The engine says what is asked of the node (word), the node decides once it holds a warm slot (REMOTE_RUN_SH
//! _ct_incremental) and says when it did (`incremental-v1`). A command that ran both ways on one tree and answered
//! differently turns its kind off again by itself (differs, without).

use crate::programs::Programs;
use crate::store::{FailureClass, JobRecord, JobState};
use fleetd_infra::crypto::sha256_hex;
use serde_json::{json, Value};

/// A list of words, each kind's one: `check=` (jobs whose programs are only cargo check and cargo clippy) and `test=`
/// (cargo test or nextest, beside those), `on`, `off`, or `again`: from the second test run of one seat in the same warm
/// slot, and then for every test run there, whose units it can use. `min_free_gb=`: under this much free on the slot's disk no
/// job is, its incremental data being about as large as the build. A kind left out is off; [] is all off.
pub const SETTING: &str = "job.incremental";
pub const DEFAULT: &[&str] = &["check=on", "test=off", "min_free_gb=120"];
/// The env pair that hands REMOTE_RUN_SH its word, `<on|again> <who> <least free GiB>`: the engine's alone.
pub const ENV: &str = "FAB_INCREMENTAL";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind { Check, Test }

impl Kind { fn word(self) -> &'static str { match self { Self::Check => "check", Self::Test => "test" } } }

#[derive(Debug, Default)]
struct Rules { check: Option<&'static str>, test: Option<&'static str>, min_free_gb: u64 }

fn rules(v: &Value) -> Result<Rules, String> {
    let bad = |w: &str| format!("policy.{SETTING}: {w} is none of check=on|off, test=on|again|off, min_free_gb=GiB");
    let mut out = Rules::default();
    for word in v.as_array().ok_or_else(|| format!("policy.{SETTING} must be a list of words"))? {
        let word = word.as_str().ok_or_else(|| bad(&word.to_string()))?;
        match word.split_once('=').ok_or_else(|| bad(word))? {
            ("check", "on") => out.check = Some("on"),
            ("test", "on") => out.test = Some("on"),
            ("test", "again") => out.test = Some("again"),
            ("check", "off") => out.check = None,
            ("test", "off") => out.test = None,
            ("min_free_gb", n) => out.min_free_gb = n.parse().map_err(|_| bad(word))?,
            _ => return Err(bad(word)),
        }
    }
    Ok(out)
}

/// The value in force: null, as a reverted setting is held, is the shipped one.
fn held<'a>(setting: Option<&'a Value>, shipped: &'a Value) -> &'a Value { setting.filter(|v| !v.is_null()).unwrap_or(shipped) }

pub fn validate(v: &Value) -> Result<(), String> { rules(v).map(|_| ()) }

/// The kind of a command, None for one that never compiles incrementally: any other program beside cargo's own, a program
/// that cannot be read, a release or named profile.
pub fn kind(command: &[String]) -> Option<Kind> {
    let programs = Programs::of(command);
    let any = |of: &[&str]| programs.names.iter().any(|n| of.contains(&n.as_str()));
    let (checks, tests) = (["cargo check", "cargo clippy"], ["cargo test", "cargo nextest"]);
    let known = |n: &String| checks.contains(&n.as_str()) || tests.contains(&n.as_str()) || matches!(n.as_str(), "cargo fmt" | "cargo metadata");
    if programs.unread || !programs.names.iter().all(known) { return None; }
    let words: Vec<&str> = command.iter().flat_map(|a| a.split_whitespace()).collect();
    if words.iter().any(|w| w.starts_with("--release") || w.starts_with("--profile")) || words.windows(3).any(|w| w[0] == "cargo" && w[2] == "-r") { return None; }
    if any(&tests) { Some(Kind::Test) } else if any(&checks) { Some(Kind::Check) } else { None }
}

/// What ENV says for `job` under the setting's value; None: a plain build. Never for a gate or land job, nor for a command
/// that already answered red on this tree with it on: its rerun is the clean one that differs judges.
pub(crate) fn word<'a>(setting: Option<&Value>, job: &JobRecord, jobs: impl Iterator<Item = &'a JobRecord>) -> Option<String> {
    let shipped = json!(DEFAULT);
    let rules = rules(held(setting, &shipped)).ok()?;
    let when = match kind(&job.command)? { Kind::Check => rules.check, Kind::Test => rules.test }?;
    if judges(job) { return None; }
    if jobs.filter(|o| same_work(o, job)).any(|o| answer(o) == Some((true, false))) { return None; }
    let seat = job.extra.get("serves").and_then(|s| s.get("seat")).and_then(Value::as_str).unwrap_or(&job.submitted_by);
    Some(format!("{when} {} {}", &sha256_hex(seat.as_bytes())[..12], rules.min_free_gb))
}

/// A gate or land job: what it compiles of the project's own code it compiles from its source.
pub(crate) fn judges(job: &JobRecord) -> bool {
    job.land_priority || job.extra.get("kind").and_then(Value::as_str) == Some("LAND") || job.extra.get("gate").is_some_and(|g| !g.is_null())
}

fn same_work(a: &JobRecord, b: &JobRecord) -> bool {
    let tree = |j: &JobRecord| j.extra.get("tree").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
    a.job_id != b.job_id && a.project == b.project && a.repo == b.repo && a.command == b.command && a.env == b.env
        && a.extra.get("input") == b.extra.get("input") && tree(a).is_some() && tree(a) == tree(b)
}

/// Whether `job` compiled incrementally and whether it passed; None when its own command gave no answer (it still runs, was
/// stopped, or its node failed it) or its node's reading is missing.
fn answer(job: &JobRecord) -> Option<(bool, bool)> {
    let passed = match job.state {
        JobState::Succeeded => true,
        JobState::Failed if job.extra.get(crate::store::FAILURE_CLASS_KEY).and_then(Value::as_str) == Some(FailureClass::Test.as_str()) => false,
        _ => return None,
    };
    let read = job.extra.get("terminal_resources")?;
    Some((read.get("incremental").and_then(Value::as_bool).unwrap_or(false), passed))
}

/// The job that did the same work as `job`, which just ended, the other way (incrementally or not) with the other answer.
pub(crate) fn differs<'a>(job: &JobRecord, jobs: impl Iterator<Item = &'a JobRecord>) -> Option<(Kind, &'a str)> {
    let kind = kind(&job.command)?;
    let (on, passed) = answer(job)?;
    jobs.filter(|o| same_work(o, job)).find(|o| answer(o) == Some((!on, !passed))).map(|o| (kind, o.job_id.as_str()))
}

/// The setting's value with `kind` off; None when it is off already.
pub(crate) fn without(setting: Option<&Value>, kind: Kind) -> Option<Value> {
    let shipped = json!(DEFAULT);
    let now = held(setting, &shipped);
    let on = rules(now).ok()?;
    match kind { Kind::Check => on.check, Kind::Test => on.test }?;
    let mut words: Vec<Value> = now.as_array()?.iter().filter(|w| w.as_str().and_then(|w| w.split_once('=')).is_none_or(|(k, _)| k != kind.word())).cloned().collect();
    words.push(json!(format!("{}=off", kind.word())));
    Some(Value::Array(words))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoreSnapshot;

    fn job(id: &str, command: &[&str], state: &str, incremental: bool) -> JobRecord {
        serde_json::from_value(json!({ "job_id": id, "project": "p", "repo": "r", "submitted_by": "ann", "command": command, "workdir": null,
            "env": {}, "state": state, "min_cores": 1, "max_cores": 1, "allocated_cores": 1, "pin_host": null, "strict": false,
            "exclude_hosts": [], "land_priority": false, "assigned_host": null, "current_attempt_id": null, "attempt_count": 1,
            "exit_code": null, "log_path": null, "artifacts": [], "created_ms": 1, "updated_ms": 1, "finished_ms": null, "displaced_by": null,
            "tree": "aa", "failure_class": (state == "FAILED").then_some("test"),
            "terminal_resources": { "incremental": incremental } })).expect("a job record")
    }

    #[test]
    fn the_kind_of_a_job_decides_whether_it_is_asked_for() {
        let asked = |setting: &Value, command: &[&str]| word(Some(setting), &job("j", command, "ACCEPTED", false), std::iter::empty()).map(|w| w.split(' ').next().unwrap().to_owned());
        let shipped = json!(DEFAULT);
        let check = ["bash", "-c", "cd rust && cargo check -p app && cargo clippy -p app 2>&1 | tail -5"];
        assert_eq!(asked(&shipped, &check).as_deref(), Some("on"));
        assert_eq!(asked(&Value::Null, &check).as_deref(), Some("on"), "reverted");
        assert_eq!(asked(&shipped, &["cargo", "test", "-p", "app"]), None, "tests ship off");
        let tests = json!(["check=off", "test=again"]);
        assert_eq!(asked(&tests, &["cargo", "test", "-p", "app"]).as_deref(), Some("again"));
        assert_eq!(asked(&tests, &check), None);
        for plain in [&["cargo", "test", "--release"][..], &["cargo", "build"], &["scripts/land-gate"], &["bash", "-c", "cargo test; scripts/land-gate"]] {
            assert_eq!(asked(&tests, plain), None, "{plain:?}");
        }
        let mut gate = job("g", &["cargo", "check"], "ACCEPTED", false);
        gate.extra.insert("gate".into(), json!({ "class": "ordinary" }));
        assert_eq!(word(None, &gate, std::iter::empty()), None);
        for bad in [json!("on"), json!(["check"]), json!(["check=again"]), json!(["min_free_gb=much"])] { assert!(validate(&bad).is_err(), "{bad}"); }
    }

    /// A red with it on is run again without it, and a different answer then turns its kind off, in fabd's policy file too.
    #[test]
    fn a_differing_answer_turns_the_kind_off() {
        let tests = &["cargo", "test", "-p", "app"];
        let dir = std::env::temp_dir().join(format!("fab-incremental-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::FabConfig::for_dir(&dir);
        let mut snap = StoreSnapshot::new("d", 1, String::new());
        snap.settings.insert(SETTING.into(), json!(["check=on", "test=on", "min_free_gb=0"]));
        snap.jobs.insert("red".into(), job("red", tests, "FAILED", true));
        assert_eq!(word(snap.settings.get(SETTING), &job("again", tests, "ACCEPTED", false), snap.jobs.values()), None, "the clean rerun");
        let turn = |snap: &mut StoreSnapshot, state: &str| {
            snap.jobs.insert("again".into(), job("again", tests, state, false));
            crate::engine::JobEngine::end_differing_incremental(snap, "again", &config);
            snap.settings[SETTING].clone()
        };
        assert_eq!(turn(&mut snap, "FAILED"), json!(["check=on", "test=on", "min_free_gb=0"]), "red both ways is the code's");
        let off = json!(["check=on", "min_free_gb=0", "test=off"]);
        assert_eq!(turn(&mut snap, "SUCCEEDED"), off);
        assert_eq!(crate::policy_file::value(&config, SETTING), Some(off));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
