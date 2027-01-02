//! All of it is read from fab's records of the jobs, never from the words of a command. A later green job on
//! the tree answers a red when its command is the same, or when its summary names the red's crate or Go
//! package. `land.own_red_mode` `tree` refuses unless `--because WHY` is given, or a reason is already
//! recorded on the row for this lane and tree; `count` only writes a row to `_global/.state/land-own-red.jsonl`.
//! A fab that is slow (2 s), silent or unreadable lets the change in.

use super::git;
use fleetd_infra::child::bounded;
use fleetd_infra::guardmodes;
use fleetd_infra::shell;
use fleetd_infra::time::UtcTimestamp;
use fleetd_land::kinds::{Fault, Place, TestId};
use fleetd_land::{desk, heads, project};
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::{guard_modes, Product};
use fleetd_store::settings::val;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SETTING_KEY: &str = "land.own_red_mode";
const RECORD_REL: &str = "_global/.state/land-own-red.jsonl";
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// A job that changes its files before it tests is a planted red, not the change's own.
const PLANTS: [&str; 11] = [
    "sed -i", "sed --in-place", "patch -", "git apply", "git checkout", "git revert", "git restore", "git reset",
    "git stash", "git am ", "git cherry-pick",
];

/// A red test: `[crate, suite, test]`, or `["go", package, test]`, as the refusal and the row name it.
pub(crate) type Test = [String; 3];

/// Match the repository as `project::goes_where` does. A local rename must not silence the question.
fn own_remote() -> Option<String> {
    let default = val::to_serde(Catalog::shipped_fleet_arc().default_of(project::PROJECTS)?);
    let (_, row) = default.as_array()?.first()?.as_str()?.split_once('=')?;
    let row: Value = serde_json::from_str(row.trim()).ok()?;
    let remote = fleetd_infra::routeread::normalize_remote(row["url"].as_str()?);
    (!remote.is_empty()).then_some(remote)
}

/// The id the owner's `judge.guard_modes` names this question by, as its record file is named.
const GUARD: &str = "land-own-red";

/// Every value but `count` and an unreadable one refuses; `refuse`, a mode that was, reads as `tree`.
fn refuses(fleet: &Product) -> bool {
    let set = fleet.lookup(SETTING_KEY, None).map(|(v, _)| val::to_serde(&v));
    matches!(set.as_ref().and_then(Value::as_str).map(str::trim), Some("tree" | "refuse"))
}

/// `Err` asks for a reason; `Ok` holds what is said of a red the owner made only a note (`judge.guard_modes`).
#[allow(clippy::too_many_arguments)]
pub(super) fn check(
    fab: &Path,
    fleet_home: &Path,
    fleet: &Product,
    lane_dir: &Path,
    project: (&str, &str),
    branch: &str,
    seat: &str,
    place: &Place,
    because: Option<&str>,
) -> Result<Vec<String>, Fault> {
    check_within(QUERY_TIMEOUT, fab, fleet_home, fleet, lane_dir, project, branch, seat, place, because)
}

#[allow(clippy::too_many_arguments)]
fn check_within(
    timeout: Duration,
    fab: &Path,
    fleet_home: &Path,
    fleet: &Product,
    lane_dir: &Path,
    project: (&str, &str),
    branch: &str,
    seat: &str,
    place: &Place,
    because: Option<&str>,
) -> Result<Vec<String>, Fault> {
    // A landing generation's suffix (`lane/foo~2`) is not part of the lane fab knows.
    let lane = branch.split('~').next().unwrap_or("").trim();
    let (project, url) = project;
    if lane.is_empty() || own_remote().is_none_or(|ours| ours != fleetd_infra::routeread::normalize_remote(url)) {
        return Ok(Vec::new());
    }
    let Some(jobs) = lane_jobs(fab, lane_dir, lane, timeout) else {
        return Ok(Vec::new());
    };
    let tree = place.tree.as_str();
    let all = open_reds(&jobs, tree);
    if all.is_empty() {
        return Ok(Vec::new());
    }
    let main = main_reds(fleet_home, project);
    let details: Vec<String> = all.iter().map(|(job, test)| red_detail_line(job, test, main.as_ref())).collect();
    let Some((job, test)) = all.iter().find(|(_, test)| main.as_ref().is_none_or(|m| !red_on_main(test, m))) else {
        return Ok(details);
    };
    let test = test.join(" ");
    let record_path = fleet_home.join(RECORD_REL);
    // The reason stays with the row: a later call sees the reason this lane and tree
    // already recorded for this red, so an answered red is not asked of again.
    let because = because.map(str::to_owned).or_else(|| held_reason(&record_path, lane, tree, &test));
    let mut turned = Vec::new();
    let refusal = (because.is_none() && refuses(fleet))
        .then(|| {
            let mut msg = format!("your job {job} shows {test} red on this tree: cured since, or not yours? Answer with --because WHY");
            for line in &details {
                msg.push('\n');
                msg.push_str(line);
            }
            msg
        })
        .and_then(|refusal| {
            guard_modes(fleet).stands(GUARD, refusal, &mut turned)
        });
    let event = match (&because, &refusal) {
        (Some(_), _) => "checked",
        (None, Some(_)) => "asked",
        (None, None) => "would have asked",
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let at = UtcTimestamp::from_unix_parts(now.as_secs() as i64, 0).map(UtcTimestamp::format_utc_seconds);
    let mut row = json!({
        "event": event, "at": at.unwrap_or_default(), "at_ms": now.as_millis() as u64,
        "project": project, "lane": lane, "seat": seat, "commit": place.commit.as_str(), "tree": tree,
        "job": job, "job_tree": tree, "test": test,
    });
    if let Some(why) = &because {
        row["because"] = json!(why);
    }
    for down in &turned {
        down.count(&fleet_home.join("_global"), guardmodes::BYPASS_PREFIX, Some(seat));
        row["mode"] = json!(down.mode.word());
    }
    record(&record_path, &row);
    match refusal {
        Some(refusal) => Err(Fault(refusal)),
        None => Ok(turned.into_iter().filter_map(|down| down.said).collect()),
    }
}

/// `fab job list --lane LANE --compact --json` under a hard timeout; `None` lets the change in.
fn lane_jobs(fab: &Path, lane_dir: &Path, lane: &str, timeout: Duration) -> Option<Vec<Value>> {
    let mut cmd = Command::new(fab);
    cmd.args(["job", "list", "--lane", lane, "--compact", "--json"]).current_dir(lane_dir);
    for name in git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    let ran = bounded(&mut cmd, None, timeout).ok()?; // fail-open-allow: fab unreachable or timeout lets change in silently
    if !ran.ok() {
        return None;
    }
    crate::land::shared::last_json(ran.out_text().trim())?.get("jobs")?.as_array().cloned()
}

/// What `fleet q main` shows red on `project`: part, program folder, test name.
/// `None` when the landing log cannot be read (gating fails open to refusing own reds, while output names it honestly).
fn main_reds(fleet_home: &Path, project: &str) -> Option<BTreeSet<Test>> {
    let open = heads::open_reds_of(&desk::log_of(fleet_home, project)).ok()?; // fail-open-allow: unreadable log reports unreadable and treats no test as red on main
    Some(open.iter().map(|r| of_main(&r.test)).collect())
}

/// Exact `fleet q main` and `fab test --ref origin/main` commands to compare base vs tip for one red test.
fn compare_command([krate, _, name]: &Test) -> String {
    let q_main = format!("fleet q main {}", shell::quote(name));
    let base_run = if krate == "go" {
        let top = name.split('/').next().unwrap_or(name);
        if !top.is_empty() && !top.contains(' ') {
            format!("fab test --ref origin/main {}", shell::quote(top))
        } else {
            format!("fab test --ref origin/main -- go test -run {}", shell::quote(&format!("^{name}$")))
        }
    } else if !name.contains(' ') {
        format!("fab test --ref origin/main {}", shell::quote(name))
    } else {
        format!("fab test --ref origin/main -- cargo test -p {} -- {}", shell::quote(krate), shell::quote(name))
    };
    format!("{q_main}; {base_run}")
}

/// One summary line per unanswered red test: whether it is already in `main_reds` plus exact base-vs-tip commands.
fn red_detail_line(job: &str, test: &Test, main: Option<&BTreeSet<Test>>) -> String {
    let status = match main {
        Some(m) if red_on_main(test, m) => "already in main_reds",
        Some(_) => "not in main_reds",
        None => "main_reds unreadable",
    };
    format!("own_red: {} (job {job}): {status}; compare base vs tip: {}", test.join(" "), compare_command(test))
}

/// A red test of main in the words a job's row is compared with.
pub(crate) fn of_main(test: &TestId) -> Test {
    [test.part().to_owned(), test.program()[1].clone(), test.name().to_owned()]
}

/// One row of a job's `red_tests` as fab recorded it; a word it lacks is empty.
pub(crate) fn named(red: &Value) -> Test {
    let text = |key: &str| red[key].as_str().unwrap_or("").to_owned();
    match text("runner").as_str() {
        "go" => ["go".to_owned(), text("package"), text("test")],
        _ => [text("crate"), text("suite"), text("test")],
    }
}

pub(crate) fn red_on_main([krate, suite, test]: &Test, main: &BTreeSet<Test>) -> bool {
    if krate != "go" {
        return main.contains(&[krate.clone(), suite.clone(), test.clone()]);
    }
    // Go: `suite` is the package's import path, main names its folder; a subtest is red with its test.
    main.iter().any(|[part, program, name]| {
        let folder: Vec<&str> = [part, program].into_iter().map(String::as_str).filter(|s| !matches!(*s, "" | "." | "(root)")).collect();
        let folder = folder.join("/");
        let parent = !test.starts_with("TestSuites/") && test.split('/').next() == Some(name);
        (test == name || parent) && (*suite == folder || suite.ends_with(&format!("/{folder}")))
    })
}

/// Every unanswered red test of a job on `tree`, newest failing job first.
fn open_reds(jobs: &[Value], tree: &str) -> Vec<(String, Test)> {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
    let finished = |job: &Value| job["finished_ms"].as_u64().unwrap_or(0);
    let whole = |job: &Value| job["command_truncated"].as_bool() != Some(true);
    let mut here: Vec<&Value> = jobs.iter().filter(|j| j["terminal"] == true && j["tree"] == tree).collect();
    here.sort_by_key(|j| (finished(j), text(j, "id")));
    let mut open: BTreeMap<Test, &Value> = BTreeMap::new();
    for job in here {
        let summary = text(job, "test_summary");
        if job["state"] == "FAILED" && job["failure_class"] == "test" {
            let words: Vec<&str> = job["command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let words = words.join(" ");
            if PLANTS.iter().any(|plant| words.contains(plant)) {
                continue;
            }
            for red in job["red_tests"].as_array().into_iter().flatten() {
                let test = named(red);
                if test.iter().all(|word| !word.is_empty()) {
                    open.insert(test, job);
                }
            }
        } else if job["state"] == "SUCCEEDED" && job["tests_ran"].as_u64() != Some(0) && !summary.contains("failed") {
            // "9 tests in fleetd-hooks, 1 in fleetd-chat"
            let ran: BTreeSet<&str> = summary.split(", ").filter_map(|p| p.split_once(" in ")?.1.split_whitespace().next()).collect();
            open.retain(|[krate, suite, _], red| {
                let same = whole(job) && whole(red) && job["command"] == red["command"];
                !same && !ran.contains(if krate == "go" { suite.as_str() } else { krate.as_str() })
            });
        }
    }
    let mut ranked: Vec<(u64, String, Test)> = open.into_iter().map(|(test, job)| (finished(job), text(job, "id"), test)).collect();
    ranked.sort_by_key(|(ms, id, test)| Reverse((*ms, id.clone(), test.clone())));
    ranked.into_iter().map(|(_, id, test)| (id, test)).collect()
}

/// The newest red test of a job on `tree` that no later green job there answered and main does not have.
#[cfg(test)]
fn unanswered(jobs: &[Value], tree: &str, main: &BTreeSet<Test>) -> Option<(String, Test)> {
    open_reds(jobs, tree).into_iter().find(|(_, test)| !red_on_main(test, main))
}

/// The reason this lane and tree already recorded for this red, if any; an unreadable file holds none.
fn held_reason(path: &Path, lane: &str, tree: &str, test: &str) -> Option<String> {
    std::fs::read_to_string(path).unwrap_or_default() // fail-open-allow: a missing file holds no reason
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|old| old["lane"] == json!(lane) && old["tree"] == json!(tree) && old["test"] == json!(test))
        .filter_map(|old| old["because"].as_str().map(str::to_owned))
        .next()
}

/// Appends `row`, once per event, project, lane, tree and test. A record never stands in the way of a landing.
fn record(path: &Path, row: &Value) {
    let held = std::fs::read_to_string(path).unwrap_or_default(); // fail-open-allow: a missing file is simply begun
    let seen = held.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).any(|old| {
        ["event", "project", "lane", "tree", "test"].iter().all(|key| old[*key] == row[*key])
    });
    if seen {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent); // fail-open-allow: count record never blocks landing
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) { // fail-open-allow: count record never blocks landing
        // One string with its newline, handed over with one write: a row is never torn by a second writer at the same moment.
        let _ = f.write_all(format!("{row}\n").as_bytes()); // fail-open-allow: count record never blocks landing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::kinds::{Answer, ChangeId, Check, Landed, Oid, Proof, TestId};
    use fleetd_land::log::{Event, Log, Rows};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    const LANE: &str = "lane/demo";
    const TREE: &str = "e31218a721a4b09b67b8e32e633db8e2dc584eca";
    const OTHER_TREE: &str = "1111111111111111111111111111111111111111";
    const TEST: &str = "remote_node_runner::executes_observes_snapshots_and_cancels";

    fn oid(c: &str) -> Oid {
        Oid::try_from(c.repeat(40)).unwrap()
    }

    fn red_job() -> Value {
        json!({
            "id": "job_red", "state": "FAILED", "terminal": true, "failure_class": "test", "tree": TREE,
            "finished_ms": 100, "tests_ran": 1, "test_summary": "1 test in fleetd-fab (1 failed)",
            "command": ["cargo", "test", "-p", "fleetd-fab", "--test", "suite"],
            "red_tests": [{"runner": "cargo", "crate": "fleetd-fab", "suite": "suite", "test": TEST}],
        })
    }

    fn green_job(tree: &str, ms: u64, command: &[&str], summary: &str) -> Value {
        json!({"id": format!("job_{ms}"), "state": "SUCCEEDED", "terminal": true, "tree": tree,
            "finished_ms": ms, "tests_ran": 1, "test_summary": summary, "command": command})
    }

    fn home(tag: &str, mode: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-own-red-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("_global/land")).unwrap();
        std::fs::write(dir.join("_global/settings.json"), json!({ SETTING_KEY: mode }).to_string()).unwrap();
        dir
    }

    fn fake_fab(dir: &Path, script: &str) -> PathBuf {
        let p = dir.join("fake-fab.sh");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn enter(home: &Path, jobs: &[Value], project: (&str, &str), because: Option<&str>) -> Result<(), Fault> {
        let reply = json!({ "jobs": jobs }).to_string().replace('\'', "'\\''");
        let fab = fake_fab(home, &format!("#!/bin/sh\nprintf '%s\\n' '{reply}'\n"));
        let fleet = Product::fleet(&home.join("_global"), None, Catalog::shipped_fleet_arc());
        let place = Place { commit: oid("a"), tree: Oid::try_from(TREE.to_owned()).unwrap(), parent: oid("b") };
        check(&fab, home, &fleet, home, project, "lane/demo~2", "fleet-demopc", &place, because).map(drop)
    }

    // danger: refusal: a lane's own red on the tree handed in refuses without --because; a green job there, main's own red, another tree, a planted red, another project and a silent or slow fab do not.
    #[test]
    fn own_red_modes_clearing_filters_main_reds_and_fail_open() {
        let url = format!("{}.git", own_remote().expect("shipped fleet repository"));
        let ours = ("renamed", url.as_str());
        let home = home("all", "tree");
        let refusal = format!(
            "your job job_red shows fleetd-fab suite {TEST} red on this tree: cured since, or not yours? Answer with --because WHY\n\
             own_red: fleetd-fab suite {TEST} (job job_red): not in main_reds; compare base vs tip: fleet q main {TEST}; fab test --ref origin/main {TEST}"
        );
        for _ in 0..2 {
            assert_eq!(enter(&home, &[red_job()], ours, None).unwrap_err().0, refusal);
        }
        // Before the answer: a recorded reason would let even the wrong match through.
        enter(&home, &[red_job()], (ours.0, "https://example.org/other"), None).unwrap();
        enter(&home, &[red_job()], ours, Some("flaky on node-a")).unwrap();
        let rows: Vec<Value> = std::fs::read_to_string(home.join(RECORD_REL)).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 2, "asked once per lane and tree, then the reason: {rows:?}");
        assert_eq!(
            ["event", "lane", "seat", "tree", "job", "job_tree", "test"].map(|k| rows[0][k].as_str().unwrap().to_owned()),
            ["asked", LANE, "fleet-demopc", TREE, "job_red", TREE, &format!("fleetd-fab suite {TEST}")].map(str::to_owned),
        );
        assert_eq!((&rows[1]["event"], &rows[1]["because"]), (&json!("checked"), &json!("flaky on node-a")));
        // Another red of the same lane and tree has no reason yet, and its own rows.
        let mut other = red_job();
        other["red_tests"][0]["test"] = json!("other::red");
        assert!(enter(&home, std::slice::from_ref(&other), ours, None).unwrap_err().0.contains("other::red"));
        enter(&home, &[other], ours, Some("cured")).unwrap();
        assert_eq!(std::fs::read_to_string(home.join(RECORD_REL)).unwrap().lines().count(), 4);

        let none = BTreeSet::new();
        let open = |jobs: &[Value]| unanswered(jobs, TREE, &none).map(|(_, test)| test[2].clone());
        let same = ["cargo", "test", "-p", "fleetd-fab", "--test", "suite"];
        assert_eq!(open(&[red_job(), green_job(TREE, 200, &same, "")]), None);
        assert_eq!(open(&[red_job(), green_job(TREE, 200, &["x"], "3 tests in fleetd-land, 1 in fleetd-fab")]), None);
        for unanswering in [
            green_job(TREE, 50, &same, ""),
            green_job(OTHER_TREE, 200, &same, "1 test in fleetd-fab"),
            green_job(TREE, 200, &["x"], "1 test in fleetd-gates"),
            green_job(TREE, 200, &["x"], "1 test in fleetd-fab (1 failed)"),
        ] {
            assert_eq!(open(&[red_job(), unanswering]).as_deref(), Some(TEST));
        }
        let mut elsewhere = red_job();
        elsewhere["tree"] = json!(OTHER_TREE);
        let mut planted = red_job();
        planted["command"] = json!(["bash", "-c", "sed -i s/a/b/ x.rs && cargo test -p fleetd-fab"]);
        assert_eq!(open(&[elsewhere, planted]), None);

        let mut go_red = red_job();
        go_red["red_tests"] = json!([{"runner": "go", "package": "fleet/go/suites", "test": "TestSuites/foo"}]);
        assert_eq!(unanswered(std::slice::from_ref(&go_red), TREE, &none).unwrap().1.join(" "), "go fleet/go/suites TestSuites/foo");
        let go_main = [["go/suites".into(), ".".into(), "TestSuites/foo".into()]].into();
        assert_eq!(unanswered(&[go_red], TREE, &go_main), None);

        let log = Rows::open(&desk::log_of(&home, ours.0)).unwrap();
        let at = Place { commit: oid("1"), tree: oid("2"), parent: oid("3") };
        log.append(1000, Event::Landed(Landed::plain(ChangeId("lane/seed".into()), "ann".into(), at.clone(), 900))).unwrap();
        let test = TestId::try_from(["fleetd-fab".into(), "suite".into(), TEST.into()]).unwrap();
        log.append(1010, Event::Answered(Proof { check: Check::Test(test), place: at, answer: Answer::Failed, inputs: None, runner: "node-a".into(), job: "job_main_red".into(), started_ms: 1005, ended_ms: 1010, core_ms: 5, tests_ms: 0 })).unwrap();
        enter(&home, &[red_job()], ours, None).unwrap();
        let _ = std::fs::remove_dir_all(&home);

        // A question the owner turned down is counted where every guard's is, or he can never judge it again.
        let home = self::home("turned", "tree");
        let modes = |mode: &str| json!({ SETTING_KEY: "tree", guardmodes::KEY: { GUARD: mode } }).to_string();
        for mode in ["note", "off"] {
            std::fs::write(home.join("_global/settings.json"), modes(mode)).unwrap();
            enter(&home, &[red_job()], ours, None).unwrap();
        }
        let rows: Vec<Value> = std::fs::read_to_string(home.join("_global/.state/friction.jsonl")).unwrap_or_default().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let counted: Vec<_> = rows.iter().map(|r| ["guard", "seat", "reason"].map(|k| r[k].as_str().unwrap_or_default().to_owned())).collect();
        assert_eq!(counted, ["note", "off"].map(|mode| [GUARD.to_owned(), "fleet-demopc".into(), format!("bypass:{mode}.{GUARD}")]));
        let _ = std::fs::remove_dir_all(&home);

        // A mode that was still refuses; a fab that is slow or not there lets the change in.
        let home = self::home("fail-open", "refuse");
        assert!(enter(&home, &[red_job()], ours, None).is_err());
        // The reason stays with the row: a later call without --because sees the reason this
        // lane and tree recorded and lets the change in.
        enter(&home, &[red_job()], ours, Some("cured on main since")).unwrap();
        enter(&home, &[red_job()], ours, None).unwrap();
        let fleet = Product::fleet(&home.join("_global"), None, Catalog::shipped_fleet_arc());
        let place = Place { commit: oid("a"), tree: Oid::try_from(TREE.to_owned()).unwrap(), parent: oid("b") };
        let after = home.join("after-sleep");
        let slow = fake_fab(&home, &format!("#!/bin/sh\nsleep 5\ntouch '{}'\n", after.display()));
        check_within(Duration::from_millis(100), &slow, &home, &fleet, &home, ours, LANE, "fleet-demopc", &place, None).unwrap();
        assert!(!after.exists(), "timeout must terminate slow fab before completion");
        check(&home.join("no-such-fab"), &home, &fleet, &home, ours, LANE, "fleet-demopc", &place, None).unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    // danger: refusal: without main_reds status and exact base-vs-tip compare commands on each red test, an author cannot tell whether a red is already on main or verify base vs tip before overriding with --because.
    #[test]
    fn own_red_names_main_reds_status_and_base_vs_tip_compare_command_for_each_red() {
        let url = format!("{}.git", own_remote().expect("shipped fleet repository"));
        let ours = ("renamed", url.as_str());
        let check_lines = |home: &Path, jobs: &[Value]| -> Result<Vec<String>, Fault> {
            let reply = json!({ "jobs": jobs }).to_string().replace('\'', "'\\''");
            let fab = fake_fab(home, &format!("#!/bin/sh\nprintf '%s\\n' '{reply}'\n"));
            let fleet = Product::fleet(&home.join("_global"), None, Catalog::shipped_fleet_arc());
            let place = Place { commit: oid("a"), tree: Oid::try_from(TREE.to_owned()).unwrap(), parent: oid("b") };
            check(&fab, home, &fleet, home, ours, "lane/demo~2", "fleet-demopc", &place, None)
        };

        // 1. Single own red (not in main_reds): refusal names status + exact fleet q main and fab test --ref origin/main.
        let home = self::home("compare-own", "tree");
        let err = check_lines(&home, &[red_job()]).unwrap_err().0;
        assert!(err.contains("not in main_reds"), "must name not in main_reds: {err}");
        assert!(err.contains(&format!("fleet q main {TEST}")), "must print fleet q main command: {err}");
        assert!(err.contains(&format!("fab test --ref origin/main {TEST}")), "must print fab test --ref origin/main command: {err}");

        // 2. Red already in main_reds: landing is allowed and lines still report already in main_reds + compare command.
        let log = Rows::open(&desk::log_of(&home, ours.0)).unwrap();
        let at = Place { commit: oid("1"), tree: oid("2"), parent: oid("3") };
        log.append(1000, Event::Landed(Landed::plain(ChangeId("lane/seed".into()), "ann".into(), at.clone(), 900))).unwrap();
        let test = TestId::try_from(["fleetd-fab".into(), "suite".into(), TEST.into()]).unwrap();
        log.append(1010, Event::Answered(Proof { check: Check::Test(test), place: at, answer: Answer::Failed, inputs: None, runner: "node-a".into(), job: "job_main_red".into(), started_ms: 1005, ended_ms: 1010, core_ms: 5, tests_ms: 0 })).unwrap();
        let lines = check_lines(&home, &[red_job()]).unwrap().join("\n");
        assert!(lines.contains("already in main_reds"), "must name already in main_reds: {lines}");
        assert!(lines.contains(&format!("fleet q main {TEST}")), "must print fleet q main command: {lines}");
        assert!(lines.contains(&format!("fab test --ref origin/main {TEST}")), "must print fab test --ref origin/main command: {lines}");

        // 3. Mixed tree: one red in main_reds and one own Go subtest red -> refusal names both with their status and commands.
        let mut go_red = red_job();
        go_red["id"] = json!("job_go");
        go_red["finished_ms"] = json!(200);
        go_red["red_tests"] = json!([{"runner": "go", "package": "fleet/go/suites", "test": "TestSuites/foo"}]);
        let mixed_err = check_lines(&home, &[red_job(), go_red]).unwrap_err().0;
        assert!(mixed_err.contains(&format!("fleetd-fab suite {TEST} (job job_red): already in main_reds")), "must include main red status: {mixed_err}");
        assert!(mixed_err.contains("go fleet/go/suites TestSuites/foo (job job_go): not in main_reds"), "must include own Go red status: {mixed_err}");
        assert!(mixed_err.contains("fleet q main TestSuites/foo"), "must include Go fleet q main command: {mixed_err}");
        assert!(mixed_err.contains("fab test --ref origin/main TestSuites"), "must include Go fab test --ref origin/main command: {mixed_err}");
        let _ = std::fs::remove_dir_all(&home);

        // 4. Unreadable landing log: fails open for gating and reports main_reds unreadable rather than falsely saying not in main_reds.
        let home = self::home("compare-unreadable", "tree");
        std::fs::write(desk::log_of(&home, ours.0), "not valid json\n").unwrap();
        let unreadable_err = check_lines(&home, &[red_job()]).unwrap_err().0;
        assert!(unreadable_err.contains("main_reds unreadable"), "must report unreadable main_reds: {unreadable_err}");
        assert!(!unreadable_err.contains("not in main_reds"), "must not claim not in main_reds when log unreadable: {unreadable_err}");
        assert!(unreadable_err.contains(&format!("fab test --ref origin/main {TEST}")), "must still print compare command: {unreadable_err}");
        let _ = std::fs::remove_dir_all(&home);

        // 5. Cargo test name with spaces (doc test) is shell-quoted and uses explicit cargo test -p fallback.
        let home = self::home("compare-space", "tree");
        let mut doc_red = red_job();
        doc_red["red_tests"] = json!([{"runner": "cargo", "crate": "fleetd-fab", "suite": "fleetd_fab", "test": "src/lib.rs - foo (line 1)"}]);
        let doc_err = check_lines(&home, &[doc_red]).unwrap_err().0;
        assert!(doc_err.contains("fleet q main 'src/lib.rs - foo (line 1)'"), "must shell-quote fleet q main: {doc_err}");
        assert!(doc_err.contains("fab test --ref origin/main -- cargo test -p fleetd-fab -- 'src/lib.rs - foo (line 1)'"), "must shell-quote cargo fallback: {doc_err}");
        let _ = std::fs::remove_dir_all(&home);
    }
}
