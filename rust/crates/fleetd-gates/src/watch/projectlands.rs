//! `fleet q lands --project P | --all` (gen3 fleetd/projectlands.py, d4994c5005 and 64278a2c66, task/12352): the lands and
//! rung times of a project that does not land through `fleet land`, read from fab's own job records.
//!
//! A project with no trunk reflog here has one fleet-readable record of a land: the pre-push rung's own fab job (a
//! `bash -c` argv that prints PUSH-START per module, or a job that serves `land`). The read lists the project's TEST jobs
//! through `fab job list` run from the project's own checkout (the binding fabd grants job.list to), then `fab job get`
//! per job in the window. A land is a distinct pushed tip whose rung job SUCCEEDED; commit-to-main is the tip commit's
//! author time to the job's finish (the records carry no lane's first commit, so it is the tip-commit reading, said as
//! such). Anything that does not read says UNKNOWN with the reason, never a zero it did not measure.
//!
//! Gen3 meant this answer and never served it: `lands_query` returned `answer`'s `(lines, rc)` pair and kernel.py:1014
//! wrapped it in `list()`, so the client was handed an array where a line belongs and refused the reply (rc 2, "cannot
//! unmarshal array into cliAnswer.lines.0"). Gen5 serves the lines and the rc gen3's `answer` computed; the difference is
//! ledger/divergences.jsonl `q-lands-project-answers`.

use fleetd_infra::child::capped;
use fleetd_infra::fs::{read_no_follow, shared_target};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// gen3 LIST_LIMIT: how many jobs one `fab job list` asks for.
const LIST_LIMIT: &str = "500";
/// gen3 GET_WORKERS: `fab job get` calls in flight at once.
const GET_WORKERS: usize = 8;
/// gen3 `_run`'s timeouts: 90 s for a fab call, 30 s for the tip commit's git read.
const FAB_TIMEOUT: Duration = Duration::from_secs(90);
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const OUTPUT_CAP: usize = 64 << 20;
/// The registry read's bound: the live one is about 85 KB.
const REGISTRY_MAX: u64 = 16 << 20;

/// One fab CLI call from a checkout: (checkout, words) -> its stdout when it exited 0, else None (gen3 `_run`).
pub type Fab<'a> = &'a (dyn Fn(&Path, &[&str]) -> Option<String> + Sync);

/// Does this `fleet q lands` call ask for another project's lands (gen3 land.py:1054)?
pub fn asks(args: &[String]) -> bool {
    args.iter().any(|a| a == "--project" || a == "--all")
}

/// <fleet home>/_global/registry.json (gen3 `registry_path`).
pub fn registry_path(fleet_home: &Path) -> PathBuf {
    fleet_home.join("_global").join("registry.json")
}

/// The real fab call: `fab <words>` from the checkout, bounded (gen3 `_run`).
pub fn fab_cli(repo: &Path, words: &[&str]) -> Option<String> {
    let mut cmd = Command::new("fab");
    cmd.args(words).current_dir(repo);
    let got = capped(&mut cmd, None, FAB_TIMEOUT, OUTPUT_CAP).ok()?;
    (got.finished() && got.code() == Some(0)).then(|| String::from_utf8_lossy(&got.out).into_owned())
}

/// {name: checkout} of the registry's active git projects whose path is a directory (gen3 `registry_projects` over
/// registryread.read_projects), or why the registry did not read. Gen3 answered both "did not read" and "read, with no
/// git project" as {} and refused both; gen5 keeps the two apart (DECISIONS 12-03: readers never collapse), so a registry
/// that reads names each asked project's line and only an unread one is refused.
fn registry_projects(path: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut out = BTreeMap::new();
    let target = shared_target(path).map_err(|e| e.to_string())?;
    let (raw, cut) = read_no_follow(&target, REGISTRY_MAX, false)
        .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "not there".to_string() } else { e.to_string() })?;
    if cut {
        return Err(format!("larger than {REGISTRY_MAX} bytes"));
    }
    let doc = serde_json::from_slice::<Value>(&raw).map_err(|e| e.to_string())?;
    let Some(doc) = doc.as_object() else { return Err("the registry document is not an object".into()) };
    let Some(projects) = doc.get("projects").and_then(Value::as_object) else { return Ok(out) };
    for (name, rec) in projects {
        let Some(rec) = rec.as_object() else { continue };
        let retired = rec.get("retired").is_some_and(|v| !(v.is_null() || v == &Value::Bool(false) || v.as_str() == Some("")));
        if rec.get("kind").and_then(Value::as_str) != Some("git") || retired || rec.get("status").and_then(Value::as_str) == Some("dormant") {
            continue;
        }
        if let Some(p) = rec.get("path").and_then(Value::as_str).filter(|p| Path::new(p).is_dir()) {
            out.insert(name.clone(), PathBuf::from(p));
        }
    }
    Ok(out)
}

/// gen3 `_pct`: the value at Python's round(q * (n - 1)) over the sorted finite values.
fn pct(xs: &[f64], q: f64) -> Option<f64> {
    let mut v: Vec<f64> = xs.iter().copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let i = (q * (v.len() - 1) as f64).round_ties_even().max(0.0) as usize;
    Some(v[i.min(v.len() - 1)])
}

/// gen3 `_num`.
fn num(x: Option<f64>) -> String {
    x.map_or_else(|| "UNKNOWN".into(), |n| format!("{n:.1}"))
}

/// Python's `%g` for the hours a line names.
fn g(x: f64) -> String {
    super::lands::fmt_g(x)
}

fn number(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| !v.is_boolean()).and_then(Value::as_f64)
}

/// gen3 landmeter.is_rung_job: a job serving `land` with a head, or a `bash -c` argv a later word of which prints PUSH-START.
fn is_rung_job(doc: &Value) -> bool {
    if doc.pointer("/serves/land/head").is_some_and(|h| !(h.is_null() || h == &Value::Bool(false) || h.as_str() == Some(""))) {
        return true;
    }
    let argv: Vec<&Value> = doc.get("argv").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    argv.len() > 2
        && argv[0].as_str() == Some("bash")
        && argv[1].as_str() == Some("-c")
        && argv[2..].iter().any(|w| w.as_str().is_some_and(|s| s.contains("PUSH-START")))
}

/// gen3 landmeter.run_start: the last attempt's contention payload_started_at, else started_at.
fn run_start(doc: &Value) -> Option<f64> {
    let seen = doc.get("attempts").and_then(Value::as_array).and_then(|a| a.last())?.get("contention")?;
    number(seen.get("payload_started_at")).filter(|x| *x != 0.0).or_else(|| number(seen.get("started_at")))
}

/// gen3 `job_rows`: the project's TEST job docs created in the window, or why they did not read.
fn job_rows(repo: &Path, hours: f64, now: f64, fab: Fab<'_>) -> Result<Vec<Value>, String> {
    let cut = now - hours * 3600.0;
    let Some(raw) = fab(repo, &["job", "list", "--limit", LIST_LIMIT]) else {
        return Err(format!("fab job list did not answer from {} (no binding or no grant)", repo.display()));
    };
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&raw) else {
        return Err("fab job list's answer did not parse".into());
    };
    let ids: Vec<String> = rows
        .iter()
        .filter(|r| r.get("kind").and_then(Value::as_str) == Some("TEST") && number(r.get("created_at")).unwrap_or(0.0) >= cut)
        .filter_map(|r| r.get("job_id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let next = AtomicUsize::new(0);
    let got: Mutex<Vec<(usize, Value)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..GET_WORKERS.min(ids.len()) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(id) = ids.get(i) else { break };
                let doc = fab(repo, &["job", "get", id]).and_then(|out| serde_json::from_str::<Value>(&out).ok());
                if let Some(doc) = doc.filter(Value::is_object) {
                    got.lock().unwrap_or_else(|p| p.into_inner()).push((i, doc));
                }
            });
        }
    });
    let mut docs = got.into_inner().unwrap_or_else(|p| p.into_inner());
    docs.sort_by_key(|(i, _)| *i);
    Ok(docs.into_iter().map(|(_, d)| d).filter(|d| number(d.get("created_at")).unwrap_or(0.0) >= cut).collect())
}

/// gen3 `commit_time`: the tip commit's author time (read-only git show).
fn commit_time(repo: &Path, tip: &str) -> Option<f64> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(["show", "-s", "--format=%at", tip]).current_dir(repo).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let got = capped(&mut cmd, None, GIT_TIMEOUT, 4096).ok()?;
    if !got.finished() || got.code() != Some(0) {
        return None;
    }
    String::from_utf8_lossy(&got.out).trim().parse().ok()
}

/// gen3 `read`: one project's line.
fn read(project: &str, repo: &Path, hours: f64, now: f64, fab: Fab<'_>, tip_time: &dyn Fn(&Path, &str) -> Option<f64>) -> String {
    let docs = match job_rows(repo, hours, now, fab) {
        Ok(d) => d,
        Err(why) => return format!("lands over {}h for {project}: UNKNOWN ({why})", g(hours)),
    };
    let rung: Vec<&Value> = docs.iter().filter(|d| is_rung_job(d)).collect();
    if rung.is_empty() {
        return format!(
            "lands over {}h for {project}: UNKNOWN (no push-tests rung job (PUSH-START argv) in the window: this project's pushes do not run the fleet rung, so its lands are not in job records; {} TEST job(s) read)",
            g(hours),
            docs.len()
        );
    }
    let state = |d: &Value| d.get("state").and_then(Value::as_str).unwrap_or("").to_owned();
    let terminal: Vec<&Value> = rung.iter().copied().filter(|d| matches!(state(d).as_str(), "SUCCEEDED" | "FAILED")).collect();
    let landed: BTreeSet<&str> =
        terminal.iter().filter(|d| state(d) == "SUCCEEDED").filter_map(|d| d.get("tip").and_then(Value::as_str)).collect();
    let (mut ctm, mut run, mut wait) = (Vec::new(), Vec::new(), Vec::new());
    for d in &terminal {
        let (started, finished, created) = (run_start(d), number(d.get("finished_at")), number(d.get("created_at")));
        if let (Some(c), Some(s)) = (created, started) {
            wait.push(s - c);
        }
        if let (Some(s), Some(f)) = (started, finished) {
            if f >= s {
                run.push((f - s) / 60.0);
            }
        }
        if state(d) == "SUCCEEDED" {
            let at = d.get("tip").and_then(Value::as_str).and_then(|t| tip_time(repo, t));
            if let (Some(at), Some(f)) = (at, finished) {
                if f >= at {
                    ctm.push((f - at) / 60.0);
                }
            }
        }
    }
    format!(
        "lands over {}h for {project}: {}; commit-to-main p50 {} min, p90 {} min; rung run p50 {} min, p90 {} min; node wait p50 {} s ({} rung job(s), {} TEST job(s) read)",
        g(hours),
        landed.len(),
        num(pct(&ctm, 0.5)),
        num(pct(&ctm, 0.9)),
        num(pct(&run, 0.5)),
        num(pct(&run, 0.9)),
        num(pct(&wait, 0.5)),
        rung.len(),
        docs.len()
    )
}

/// gen3 `answer`: `fleet q lands --project P [--hours H] | --all`. Ok(lines) is gen3's rc 0; Err is its rc 1.
pub fn answer(args: &[String], now: f64, default_hours: f64, registry: &Path, fab: Fab<'_>) -> Result<Vec<String>, String> {
    answer_with(args, now, default_hours, registry, fab, &commit_time)
}

fn answer_with(
    args: &[String],
    now: f64,
    default_hours: f64,
    registry: &Path,
    fab: Fab<'_>,
    tip_time: &dyn Fn(&Path, &str) -> Option<f64>,
) -> Result<Vec<String>, String> {
    let after = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1));
    let hours = match after("--hours") {
        Some(h) => h.parse::<f64>().map_err(|_| format!("--hours: {h:?} is not a number"))?,
        None => default_hours,
    };
    let all = args.iter().any(|a| a == "--all");
    let named = after("--project");
    if !all && named.is_none() {
        return Err("lands --project: name a project (--project P) or --all".into());
    }
    let reg = registry_projects(registry)
        .map_err(|why| format!("lands --project: the project registry did not read ({}: {why})", registry.display()))?;
    let names: Vec<String> = match named {
        Some(p) if !all => vec![p.clone()],
        _ => reg.keys().cloned().collect(),
    };
    Ok(names
        .iter()
        .map(|name| match reg.get(name) {
            None => format!("lands over {}h for {name}: UNKNOWN (no registered git checkout)", g(hours)),
            Some(repo) => read(name, repo, hours, now, fab, tip_time),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("projectlands-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn registry(&self, projects: Value) -> PathBuf {
            let path = self.0.join("registry.json");
            std::fs::write(&path, json!({"version": 1, "projects": projects}).to_string()).unwrap();
            path
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| (*s).to_owned()).collect()
    }

    const NOW: f64 = 1_800_000_000.0;

    fn rung(id: &str, tip: &str, state: &str, created: f64, started: f64, finished: f64) -> Value {
        json!({"job_id": id, "kind": "TEST", "state": state, "tip": tip, "created_at": created, "finished_at": finished,
               "argv": ["bash", "-c", "for m in a; do echo PUSH-START $m; done"],
               "attempts": [{"contention": {"started_at": started}}]})
    }

    /// A project registered with a git checkout reads its own fab job records: two rung jobs on one tip are one land,
    /// the lane's own TEST job is not a rung job, and a job outside the window is not read.
    #[test]
    fn a_registered_project_reads_its_rung_jobs() {
        let s = Scratch::new();
        let reg = s.registry(json!({"alpha": {"kind": "git", "path": s.0.display().to_string()}, "gone": {"kind": "git", "path": "/nonexistent/x"}}));
        let jobs = [
            rung("j1", "t1", "SUCCEEDED", NOW - 3600.0, NOW - 3540.0, NOW - 3000.0),
            rung("j2", "t1", "SUCCEEDED", NOW - 1800.0, NOW - 1790.0, NOW - 1190.0),
            json!({"job_id": "j3", "kind": "TEST", "state": "SUCCEEDED", "created_at": NOW - 60.0, "argv": ["sh", "-c", "cargo test"]}),
            rung("old", "t0", "SUCCEEDED", NOW - 90_000.0, NOW - 89_000.0, NOW - 88_000.0),
        ];
        let calls = Mutex::new(Vec::new());
        let fab = |repo: &Path, w: &[&str]| -> Option<String> {
            assert_eq!(repo, s.0.as_path(), "fab runs from the project's own checkout");
            calls.lock().unwrap().push(w.join(" "));
            match w {
                ["job", "list", "--limit", "500"] => Some(Value::Array(jobs.iter().map(|j| json!({"job_id": j["job_id"], "kind": j["kind"], "created_at": j["created_at"]})).collect()).to_string()),
                ["job", "get", id] => jobs.iter().find(|j| j["job_id"] == *id).map(Value::to_string),
                _ => None,
            }
        };
        let tip_time = |_: &Path, tip: &str| (tip == "t1").then_some(NOW - 7200.0);
        let got = answer_with(&words(&["--project", "alpha"]), NOW, 24.0, &reg, &fab, &tip_time).unwrap();
        assert_eq!(got, vec![
            "lands over 24h for alpha: 1; commit-to-main p50 70.0 min, p90 100.2 min; rung run p50 9.0 min, p90 10.0 min; node wait p50 10.0 s (2 rung job(s), 3 TEST job(s) read)".to_string()
        ]);
        assert!(!calls.lock().unwrap().iter().any(|c| c.ends_with("old")), "a job before the window is never fetched");
        let gone = answer_with(&words(&["--project", "gone", "--hours", "2"]), NOW, 24.0, &reg, &fab, &tip_time).unwrap();
        assert_eq!(gone, vec!["lands over 2h for gone: UNKNOWN (no registered git checkout)".to_string()]);
    }

    /// --all reads every registered git project in name order; a project whose pushes run no rung says why.
    #[test]
    fn all_reads_every_project_and_says_unknown_with_the_reason() {
        let s = Scratch::new();
        let reg = s.registry(json!({"b": {"kind": "git", "path": s.0.display().to_string()}, "a": {"kind": "git", "path": s.0.display().to_string()},
                                    "d": {"kind": "dir", "path": s.0.display().to_string()}}));
        let fab = |_: &Path, w: &[&str]| -> Option<String> { (w[1] == "list").then(|| "[]".to_string()) };
        let got = answer(&words(&["--all"]), NOW, 24.0, &reg, &fab).unwrap();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].starts_with("lands over 24h for a: UNKNOWN (no push-tests rung job"), "{got:?}");
        assert!(got[1].starts_with("lands over 24h for b: UNKNOWN (no push-tests rung job"), "{got:?}");
        let silent = |_: &Path, _: &[&str]| -> Option<String> { None };
        let got = answer(&words(&["--project", "a"]), NOW, 24.0, &reg, &silent).unwrap();
        assert_eq!(got[0], format!("lands over 24h for a: UNKNOWN (fab job list did not answer from {} (no binding or no grant))", s.0.display()));
    }

    /// gen3's rc 1 answers: an unread registry, or no project named.
    #[test]
    fn an_unread_registry_or_no_name_is_refused() {
        let s = Scratch::new();
        let fab = |_: &Path, _: &[&str]| -> Option<String> { panic!("no fab call without a registered project") };
        let missing = s.0.join("none.json");
        assert_eq!(answer(&words(&["--project", "x"]), NOW, 24.0, &missing, &fab).unwrap_err(),
                   format!("lands --project: the project registry did not read ({}: not there)", missing.display()));
        let reg = s.registry(json!({"staging-land": {"name": "staging-land", "path": s.0.display().to_string(), "status": "active"}}));
        assert_eq!(answer(&words(&["--project"]), NOW, 24.0, &reg, &fab).unwrap_err(), "lands --project: name a project (--project P) or --all");
        // A registry that reads but holds no git project is no refusal: the asked project has no registered checkout.
        assert_eq!(answer(&words(&["--project", "fleet"]), NOW, 24.0, &reg, &fab).unwrap(),
                   vec!["lands over 24h for fleet: UNKNOWN (no registered git checkout)".to_string()]);
        assert_eq!(answer(&words(&["--all"]), NOW, 24.0, &reg, &fab).unwrap(), Vec::<String>::new());
    }
}
