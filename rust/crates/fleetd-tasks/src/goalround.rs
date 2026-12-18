
use crate::goals::{append, Stop};
use crate::owner::posture::pct_g;
use crate::record::{closed, f, s, Row};
use crate::verbs;
use crate::Tasks;
use fleetd_infra::fs::HeldDirectory;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

const SENDER: &str = "goal-steps";
const HOST_VERBS: [&str; 3] = ["run", "test", "build"];
const HOST_STRICT_WHY: &str = "host-bound goal check: this round measures this node or records RED";
/// The most of each stream a round keeps (the metric line and the stderr tail are what it reads).
const OUTPUT_CAP: usize = 4 << 20;
/// Upper bound on concurrent `follow-round` threads spawned by [`due`]; overflow goals defer to the next pass.
const MAX_CONCURRENT_ROUNDS: usize = 4;
const DEFERRED_RECHECK_S: f64 = 1.0;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LeadEscalation {
    Disabled(&'static str),
    Scheduled {
        lead: Option<String>,
        phone_at: Option<f64>,
    },
}

#[allow(dead_code)]
pub(crate) fn owner_is_absent(settings: &crate::settings::Settings, owner_state: Option<&str>) -> bool {
    match owner_state {
        None => true,
        Some(st) => settings.follow_absent_states.iter().any(|s| s == st),
    }
}

#[allow(dead_code)]
pub(crate) fn told_page_at(
    settings: &crate::settings::Settings,
    now: f64,
    owner_state: Option<&str>,
) -> f64 {
    if owner_is_absent(settings, owner_state) {
        now
    } else {
        now + settings.follow_lead_page_grace_s as f64
    }
}

#[allow(dead_code)]
pub(crate) fn plan_lead_escalation(
    settings: &crate::settings::Settings,
    priority: Option<&str>,
    lead: Option<&str>,
    now: f64,
) -> LeadEscalation {
    if !settings.follow_escalate_to_lead {
        return LeadEscalation::Disabled("follow.escalate_to_lead is off");
    }
    let eligible = priority.is_some_and(|p| settings.follow_phone_priorities.iter().any(|allowed| allowed == p));
    let phone_at = if lead.is_none() {
        Some(now)
    } else if eligible {
        Some(now + settings.follow_phone_page_grace_s as f64)
    } else {
        None
    };
    LeadEscalation::Scheduled {
        lead: lead.map(str::to_owned),
        phone_at,
    }
}

#[allow(dead_code)]
pub(crate) fn resolve_notice_target(
    settings: &crate::settings::Settings,
    owner: &str,
    is_joined: impl Fn(&str) -> Option<String>,
) -> (String, Option<&'static str>) {
    let mut configured: Option<&str> = None;
    let owner_norm = owner.trim().trim_start_matches('@').to_lowercase();
    for word in &settings.follow_notice_targets {
        if let Some((left, right)) = word.split_once('=') {
            let left_norm = left.trim().trim_start_matches('@').to_lowercase();
            if !left_norm.is_empty() && left_norm == owner_norm {
                configured = Some(right.trim());
            }
        }
    }
    let Some(target) = configured else {
        return (owner.to_owned(), None);
    };
    match is_joined(target) {
        Some(canonical) if !canonical.is_empty() => (canonical, None),
        _ => (
            owner.to_owned(),
            Some("UNKNOWN goal-steps operator; retained for original owner."),
        ),
    }
}

#[derive(Default)]
pub(crate) struct Rounds {
    running: HashSet<String>,
    held: HashMap<String, f64>,
}

struct RunningGuard<'a> {
    tasks: &'a Tasks,
    rid: String,
    armed: bool,
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        if self.armed { self.tasks.rounds().running.remove(&self.rid); }
    }
}

impl Tasks {
    fn rounds(&self) -> std::sync::MutexGuard<'_, Rounds> {
        self.rounds.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) fn round(t: &Tasks, rid: &str, by: Option<&str>) -> Result<Row, Stop> {
    if !t.rounds().running.insert(rid.to_owned()) {
        return Err(Stop::No(format!("a round of {rid} is already running")));
    }
    held(t, rid, by)
}

/// A round already marked running: run it, record it, and release it.
fn held(t: &Tasks, rid: &str, by: Option<&str>) -> Result<Row, Stop> {
    let mut guard = RunningGuard { tasks: t, rid: rid.to_owned(), armed: true };
    let got = run(t, rid, by);
    let mut rounds = t.rounds();
    rounds.running.remove(rid);
    guard.armed = false;
    match &got {
        Ok(_) => {
            rounds.held.remove(rid);
        }
        Err(_) => {
            let retry = crate::settings::Settings::load(t.root()).map_or(600.0, |st| st.page_retry_s);
            rounds.held.insert(rid.to_owned(), crate::clock::now() + retry);
        }
    }
    got
}

/// Start due rounds up to [`MAX_CONCURRENT_ROUNDS`] concurrent threads, deferring overflow to the next pass.
/// -> (the goals started, seconds until the next is due).
pub fn due(t: &Arc<Tasks>) -> Result<(Vec<String>, Option<f64>), String> {
    let now = crate::clock::now();
    let at: Vec<(String, f64)> = t.with_record(|r| {
        r.refresh()?;
        Ok(r.items(false).into_iter().filter_map(|rec| verbs::round_at(rec).map(|at| (s(rec, "id").to_owned(), at))).collect())
    })?;
    let (mut started, mut next) = (Vec::new(), None::<f64>);
    for (rid, at) in at {
        enum Action { Skip, Later(f64), Deferred, Start }
        let action = {
            let mut rounds = t.rounds();
            let at = rounds.held.get(&rid).map_or(at, |until| at.max(*until));
            if rounds.running.contains(&rid) { Action::Skip }
            else if at > now { Action::Later(at - now) }
            else if rounds.running.len() >= MAX_CONCURRENT_ROUNDS { Action::Deferred }
            else { rounds.running.insert(rid.clone()); Action::Start }
        };
        match action {
            Action::Skip => continue,
            Action::Later(wait) => { next = Some(next.map_or(wait, |n| n.min(wait))); continue; }
            Action::Deferred => { next = Some(next.map_or(DEFERRED_RECHECK_S, |n| n.min(DEFERRED_RECHECK_S))); continue; }
            Action::Start => {}
        }
        let (tasks, id) = (Arc::clone(t), rid.clone());
        let spawned = std::thread::Builder::new().name("follow-round".into()).spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { let _ = held(&tasks, &id, None); }));
        });
        if let Err(e) = spawned {
            t.rounds().running.remove(&rid);
            return Err(format!("{rid}: the round did not start ({e})"));
        }
        started.push(rid);
    }
    Ok((started, next))
}

fn run(t: &Tasks, rid: &str, by: Option<&str>) -> Result<Row, Stop> {
    let (rec, st) = t.with_record(|r| {
        r.refresh()?;
        Ok((r.get(rid).cloned(), r.settings.goalloop.clone()))
    })?;
    let Some(rec) = rec else {
        return Err(Stop::No(format!("no follow-through record {rid}")));
    };
    let Some(check) = verbs::obj(&rec, "check").cloned() else {
        return Err(Stop::No(format!("{rid} has no check — `fab goal revise {rid} --check CMD --bar B`")));
    };
    let inputs: Vec<String> =
        check.get("inputs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let (stage, stage_err) = if inputs.is_empty() {
        (None, None)
    } else {
        match stage_path(t.root(), &st.stage_dir, rid) {
            Ok(dir) => (Some(dir), None),
            Err(e) => (None, Some(e)),
        }
    };
    let (argv, why) = argv_of(&st.run_argv, &check, stage.as_deref());
    let began = crate::clock::now();
    let ran = (|| {
        if let Some(why) = stage_err.or(why) {
            return Err(why);
        }
        let Some(path) = &stage else {
            return Ok(run_check(&argv, st.check_timeout_s));
        };
        let dir = open_stage(t.root(), path)?;
        let staged = stage_inputs(&dir, &inputs, st.input_head_bytes);
        // The runner still receives --input <path>; only the resident's staging operations use this handle.
        let ran = staged.map(|()| run_check(&argv, st.check_timeout_s));
        // Best effort after the round, including a partial write; the next round checks its pre-cleanup.
        let _ = unstage(&dir);
        ran
    })();
    let (rc, out, err, why) = match ran {
        Ok((rc, out, err)) => (rc, out, err, None),
        Err(why) => (127, String::new(), String::new(), Some(why)),
    };
    let metric = out
        .lines()
        .filter_map(|line| line.strip_prefix(st.metric_marker.as_str()))
        .filter_map(|n| n.trim().parse::<f64>().ok().filter(|v| v.is_finite()))
        .next_back();
    let bar = verbs::obj(&check, "bar").cloned().unwrap_or_default();
    let (op, value) = (s(&bar, "op").to_owned(), f(&bar, "value").unwrap_or(0.0));
    let passed = why.is_none() && metric.is_some_and(|m| if op == "<=" { m <= value } else { m >= value });
    let tail = stderr_tail(&err);
    let why = why.or_else(|| {
        metric.is_none().then(|| {
            format!("rc {rc} and no {} line{}", st.metric_marker, if tail.is_empty() { String::new() } else { format!("; stderr: {tail}") })
        })
    });
    let recorded = t.with_record(|r| {
        r.refresh()?;
        let current = r.get(rid).cloned().unwrap_or(rec);
        let was = s(&current, "state").to_owned();
        let state = match was.as_str() {
            _ if closed(&current) => was.clone(),
            _ if passed => "met".to_owned(),
            "open" | "active" => "active".to_owned(),
            _ => was.clone(),
        };
        let mut result = json!({"at": began, "metric": metric, "pass": passed, "rc": rc, "why": why, "bar": format!("{op}{}", pct_g(value))});
        if let (true, Some(m)) = (passed && state == "met" && was != "met", metric) {
            result["next_bar"] = Value::from(next_bar(m, &op, st.raise_ratio));
        }
        let mut new = current.clone();
        new.insert("round".into(), result);
        new.insert("rounds".into(), Value::from(current.get("rounds").and_then(Value::as_u64).unwrap_or(0).saturating_add(1)));
        new.insert("touched".into(), Value::from(crate::clock::now()));
        new.insert("state".into(), Value::from(state));
        let note = Value::from(if passed { "PASS" } else { "FAIL" });
        Ok(append(r, new, "round", by.unwrap_or(SENDER), note, Some(current), false))
    });
    recorded?
}

/// Expand `{cmd}` and `{repo}` in a single pass so substituted values are never re-expanded.
fn expand_word(word: &str, cmd: &str, repo: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut rest = word;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("{cmd}") {
            out.push_str(cmd);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{repo}") {
            out.push_str(repo);
            rest = after;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

fn argv_of(run_argv: &[String], check: &Row, stage: Option<&Path>) -> (Vec<String>, Option<String>) {
    let words = match host_argv(run_argv, s(check, "host")) {
        Ok(words) => words,
        Err(why) => return (Vec::new(), Some(why)),
    };
    let mut built = Vec::new();
    for word in words {
        if word == "{input}" {
            if let Some(dir) = stage {
                built.extend(["--input".to_owned(), dir.display().to_string()]);
            }
        } else {
            built.push(expand_word(&word, s(check, "cmd"), s(check, "repo")));
        }
    }
    (built, None)
}

pub(crate) fn host_argv(run_argv: &[String], host: &str) -> Result<Vec<String>, String> {
    let words = run_argv.to_vec();
    if host.is_empty() {
        return Ok(words);
    }
    if host.starts_with('-') || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("unsafe --host value {host:?}; a host name must not start with `-` or contain whitespace/control characters"));
    }
    let Some(sep) = words.iter().position(|w| w == "--") else {
        return Err(format!("goalloop.run_argv ({:?}) has no `--` between the runner's flags and the check command, so it cannot carry --host; give it a fab runner, e.g. `fab run --repo {{repo}} -- sh -c {{cmd}}`, or drop --host", words.join(" ")));
    };
    let fab = words[0].rsplit('/').next() == Some("fab") && words.get(1).is_some_and(|v| HOST_VERBS.contains(&v.as_str()));
    if !fab {
        return Err(format!("goalloop.run_argv runs the check through {:?}, and only `fab run|test|build` takes --host; --host cannot be expressed here, so nothing was pinned", words[..2.min(words.len())].join(" ")));
    }
    if words[..sep].iter().any(|w| w == "--host") {
        return Err(format!("goalloop.run_argv already pins a host ({:?}); a goal's own --host would be a second pin", words[..sep].join(" ")));
    }
    let mut out = words[..sep].to_vec();
    out.extend(["--host", host, "--strict", HOST_STRICT_WHY].map(str::to_owned));
    out.extend_from_slice(&words[sep..]);
    Ok(out)
}

fn run_check(argv: &[String], timeout_s: u64) -> (i32, String, String) {
    let Some((program, args)) = argv.split_first() else {
        return (127, String::new(), "cannot start the check: goalloop.run_argv is empty".into());
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    match fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(timeout_s), OUTPUT_CAP) {
        Ok(ran) => match ran.status {
            Some(status) => (status.code().unwrap_or_else(|| -status.signal().unwrap_or(0)), ran.out_text(), ran.err_text()),
            None => (124, String::new(), format!("the check ran past goalloop.check_timeout_s ({timeout_s}s)")),
        },
        Err(e) => (127, String::new(), format!("cannot start the check: {e}")),
    }
}

fn stderr_tail(text: &str) -> String {
    let said: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = said[said.len().saturating_sub(3)..].join(" | ");
    let n = tail.chars().count();
    if n <= 400 {
        tail
    } else {
        format!("...{}", tail.chars().skip(n - 400).collect::<String>())
    }
}

fn next_bar(metric: f64, op: &str, ratio: f64) -> String {
    if !metric.is_finite() {
        return format!("{op}0");
    }
    if !ratio.is_finite() || ratio <= 0.0 {
        return format!("{op}{}", pct_g((metric * 1e4).round() / 1e4));
    }
    let multiply = (op == "<=") == (metric >= 0.0);
    let v = if multiply { metric * ratio } else { metric / ratio };
    let v = if v.is_finite() { v } else { metric };
    format!("{op}{}", pct_g((v * 1e4).round() / 1e4))
}

/// The runner's stage pathname under `<root>/.state/<stage_dir>/<rid>`, using only normal components below `root`.
fn stage_path(root: &Path, stage_dir: &str, rid: &str) -> Result<PathBuf, String> {
    if stage_dir.is_empty()
        || stage_dir.contains(['\\', '\0'])
        || !Path::new(stage_dir).components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!("unsafe stage_dir {stage_dir:?}"));
    }
    let leaf = rid.replace('/', "-");
    if leaf.is_empty() || leaf == "." || leaf == ".." || leaf.contains(['/', '\\', '\0']) {
        return Err(format!("unsafe goal id {rid:?} for staging"));
    }
    Ok(root.join(".state").join(stage_dir).join(leaf))
}

/// Create or open one component at a time, from the fleet root through the goal's stage.
fn open_stage(root: &Path, path: &Path) -> Result<HeldDirectory, String> {
    let open = || -> io::Result<HeldDirectory> {
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        if relative.as_os_str().is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut dir = HeldDirectory::open(root)?;
        for part in relative.components() {
            let Component::Normal(name) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = dir.open_or_create_dir_child(name)?;
        }
        Ok(dir)
    };
    open().map_err(|e| format!("the stage {} did not open ({e})", path.display()))
}

fn stage_inputs(stage: &HeldDirectory, inputs: &[String], cap: u64) -> Result<(), String> {
    unstage(stage).map_err(|e| format!("the stage did not empty ({e})"))?;
    for src in inputs {
        let mut data = Vec::new();
        let read = std::fs::canonicalize(src)
            .and_then(|real| fleetd_infra::fs::open_no_follow(&real, std::fs::OpenOptions::new().read(true), true))
            .and_then(|fh| {
                if !fh.metadata()?.is_file() {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
                }
                std::io::Read::read_to_end(&mut std::io::Read::take(fh, cap), &mut data)
            });
        if let Err(e) = read {
            return Err(format!("input {src} did not read ({e})"));
        }
        if data.len() as u64 == cap && !data.ends_with(b"\n") {
            data.truncate(data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
        }
        let base = src.rsplit('/').next().unwrap_or(src);
        if base.is_empty() || base == "." || base == ".." || base.contains('\0') {
            return Err(format!("input {src} has an unsafe filename"));
        }
        stage.create_new_file_child(OsStr::new(base))
            .and_then(|mut f| io::Write::write_all(&mut f, &data))
            .map_err(|e| format!("input {src} did not stage ({e})"))?;
    }
    Ok(())
}

fn unstage(stage: &HeldDirectory) -> io::Result<()> {
    let mut result = Ok(());
    for name in stage.list_names()? {
        let removed = stage.stat_child(&name).and_then(|entry| {
            if matches!(entry.kind(), "regular file" | "symlink") {
                stage.unlink_child(&name, false)?;
            }
            Ok(())
        });
        if let Err(e) = removed {
            if e.kind() != io::ErrorKind::NotFound && result.is_ok() {
                result = Err(e);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tail_keeps_the_last_three_lines_and_a_bar_tightens_past_the_measured_value() {
        assert_eq!(stderr_tail("a\n\n b \nc\nd\n"), "b | c | d");
        assert_eq!(stderr_tail(""), "");
        assert_eq!(next_bar(1.0, ">=", 0.9), ">=1.1111");
        assert_eq!(next_bar(10.0, "<=", 0.9), "<=9");
        assert_eq!(next_bar(-10.0, "<=", 0.5), "<=-20");
    }

    #[test]
    fn a_host_pin_goes_before_the_runners_separator_or_is_refused() {
        let fab: Vec<String> = ["fab", "run", "--repo", "{repo}", "--", "sh", "-c", "{cmd}"].map(str::to_owned).to_vec();
        let pinned = host_argv(&fab, "gate-host-a").unwrap();
        assert_eq!(pinned[4..8], ["--host", "gate-host-a", "--strict", HOST_STRICT_WHY]);
        assert_eq!(pinned[8], "--");
        assert!(host_argv(&["sh".into(), "-c".into(), "{cmd}".into()], "gate-host-a").is_err());
        assert_eq!(host_argv(&fab, "").unwrap(), fab);
    }

    #[test]
    fn a_stage_copies_complete_lines_and_cleans_only_direct_files() {
        use std::os::unix::fs::DirBuilderExt;
        let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<16>().unwrap());
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!("fleetd-tasks-goalround-{suffix}"));
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let path = stage_path(&root, "rounds/inputs", "goal/1").unwrap();
        assert_eq!(path, root.join(".state/rounds/inputs/goal-1"));
        let stage = open_stage(&root, &path).unwrap();
        std::fs::create_dir(path.join("keep")).unwrap();
        std::fs::write(path.join("keep/nested.txt"), "nested\n").unwrap();
        std::fs::write(path.join("stale.txt"), "stale\n").unwrap();
        let src = root.join("in.txt");
        std::fs::write(&src, "first\nsecond\n").unwrap();

        stage_inputs(&stage, &[src.to_string_lossy().into_owned()], 8).unwrap();
        assert_eq!(std::fs::read(path.join("in.txt")).unwrap(), b"first\n");
        assert!(!path.join("stale.txt").exists());
        unstage(&stage).unwrap();
        assert!(!path.join("in.txt").exists());
        assert_eq!(std::fs::read(path.join("keep/nested.txt")).unwrap(), b"nested\n");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stage_inputs_refuses_symlink_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-goalround-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let stage = dir.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let victim = dir.join("victim.txt");
        let src = dir.join("in.txt");
        std::fs::write(&victim, "keep\n").unwrap();
        std::fs::write(&src, "attacker\n").unwrap();
        std::os::unix::fs::symlink(&victim, stage.join("in.txt")).unwrap();
        let held = open_stage(&dir, &stage).unwrap();
        let _ = stage_inputs(&held, &[src.to_string_lossy().into_owned()], 4096);
        let content = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(content, "keep\n", "stage_inputs must never overwrite symlink target");
    }

    #[test]
    fn audit16_stage_inputs_refuses_symlinked_stage_dir() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-goalround-stagedir-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let victim_dir = dir.join("victim_dir");
        std::fs::create_dir_all(&victim_dir).unwrap();
        let victim_file = victim_dir.join("precious.txt");
        std::fs::write(&victim_file, "keep\n").unwrap();
        let stage = dir.join("stage");
        std::os::unix::fs::symlink(&victim_dir, &stage).unwrap();

        let res = open_stage(&dir, &stage);
        let still_there = std::fs::read_to_string(&victim_file).ok();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "stage_inputs must refuse a symlinked stage directory");
        assert_eq!(
            still_there.as_deref(),
            Some("keep\n"),
            "stage_inputs/unstage must never delete files inside a symlinked stage target"
        );
    }

    #[test]
    fn audit16_goal_round_rejects_dotdot_rid_stage_escape() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-goalround-dotdot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let precious = dir.join(".state/precious.json");
        std::fs::write(&precious, "{\"keep\":true}\n").unwrap();
        let src = dir.join("in.txt");
        std::fs::write(&src, "hello\n").unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"goalloop.run_argv":["sh","-c","{cmd}","check","{input}"]}"#,
        )
        .unwrap();
        let tasks = Tasks::open(&dir);
        let (ledger_file, stage_dir) = tasks
            .with_record(|r| Ok((r.settings.ledger_file.clone(), r.settings.goalloop.stage_dir.clone())))
            .unwrap();
        std::fs::create_dir_all(dir.join(".state").join(&stage_dir)).unwrap();
        let row = json!({
            "id": "..",
            "kind": "goal",
            "ev": "add",
            "at": 1000.0,
            "state": "open",
            "check": {
                "cmd": "echo GOAL_METRIC=1",
                "bar": {"op": ">=", "value": 1.0},
                "inputs": [src.to_string_lossy().into_owned()]
            }
        });
        std::fs::write(dir.join(ledger_file), format!("{row}\n")).unwrap();

        let _ = round(&tasks, "..", Some("tester"));
        let still_there = std::fs::read_to_string(&precious).ok();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            still_there.as_deref(),
            Some("{\"keep\":true}\n"),
            "goal round with rid=\"..\" must never escape stage_dir and wipe .state"
        );
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn goalround_argv_of_avoids_double_substitution_and_host_rejects_flags() {
        let mut check = Row::new();
        check.insert("cmd".into(), Value::from("echo {repo}"));
        check.insert("repo".into(), Value::from("INJECTED"));
        let run_argv: Vec<String> = ["sh", "-c", "{cmd}", "--repo", "{repo}"]
            .map(str::to_owned)
            .to_vec();
        let (built, why) = argv_of(&run_argv, &check, None);
        assert!(why.is_none());
        assert_eq!(built[2], "echo {repo}", "cmd must not be re-expanded by repo");
        assert_eq!(built[4], "INJECTED");

        let fab: Vec<String> = ["fab", "run", "--repo", "{repo}", "--", "sh", "-c", "{cmd}"]
            .map(str::to_owned)
            .to_vec();
        assert!(host_argv(&fab, "--strict").is_err(), "leading-dash host must be refused");
        assert!(host_argv(&fab, "-x").is_err(), "short-flag host must be refused");

        let bar = next_bar(10.0, ">=", 0.0);
        assert!(!bar.contains("inf") && !bar.contains("NaN"), "non-finite next_bar: {bar}");
    }

    #[test]
    fn goalround_round_rejects_non_finite_metric() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-goalround-w2-inf-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = json!({"goalloop.run_argv": ["sh", "-c", "{cmd}"]});
        std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        let tasks = Tasks::open(&dir);
        let ledger_file = tasks
            .with_record(|r| Ok(r.settings.ledger_file.clone()))
            .unwrap();
        let row = json!({
            "id": "goal/1",
            "kind": "goal",
            "ev": "add",
            "at": 1000.0,
            "state": "open",
            "check": {
                "cmd": "echo GOAL_METRIC=inf",
                "bar": {"op": ">=", "value": 1.0}
            }
        });
        std::fs::write(dir.join(ledger_file), format!("{row}\n")).unwrap();
        let got = round(&tasks, "goal/1", Some("tester"));
        let _ = std::fs::remove_dir_all(&dir);
        let Ok(after) = got else {
            panic!("round should record RED row, not fail hard");
        };
        assert_eq!(
            after.get("round").and_then(|r| r.get("pass")),
            Some(&Value::Bool(false)),
            "GOAL_METRIC=inf must not pass bar"
        );
        assert_ne!(after.get("state").and_then(Value::as_str), Some("met"));
    }

    #[test]
    fn goalround_stage_inputs_rejects_fifo_without_hanging() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-goalround-w2-fifo-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        let stage = dir.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let fifo = dir.join("in.fifo");
        let ok = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let held = open_stage(&dir, &stage).unwrap();
        let fifo_s = fifo.to_string_lossy().into_owned();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(stage_inputs(&held, &[fifo_s], 4096));
        });
        let got = rx.recv_timeout(Duration::from_secs(1));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        let res = got.expect("stage_inputs must not hang on a FIFO");
        assert!(res.is_err(), "stage_inputs must reject a FIFO");
    }
    #[test]
    fn due_caps_concurrent_round_threads_and_defers_overflow() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-goalround-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = json!({"goalloop.run_argv": ["sh", "-c", "{cmd}"], "goalloop.check_timeout_s": 10});
        std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        let mut ledger = String::new();
        for i in 1..=12 {
            let row = json!({
                "id": format!("goal/{i}"), "kind": "goal", "title": format!("cap goal {i}"), "owner": "seat-a",
                "state": "open", "recheck_s": 10.0, "touched": 1.0, "rev": 1, "rounds": 0,
                "check": {"cmd": "sleep 0.3; echo GOAL_METRIC=1", "bar": {"op": ">=", "value": 1.0}},
                "ev": "add", "by": "seat-a", "at": 1.0
            });
            ledger.push_str(&row.to_string()); ledger.push('\n');
        }
        std::fs::write(dir.join("follow.jsonl"), ledger).unwrap();
        let tasks = Arc::new(Tasks::open(&dir));
        let (started, next) = due(&tasks).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !tasks.rounds().running.is_empty() && std::time::Instant::now() < deadline { std::thread::sleep(Duration::from_millis(25)); }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(started.len() <= 4, "due() spawned {} unbounded concurrent round threads for 12 due goals", started.len());
        assert!(next.is_some(), "due() must schedule a prompt recheck when overflow goals are deferred");
    }

    #[test]
    fn running_guard_releases_slot_on_panic_unwind() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-goalround-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tasks = Tasks::open(&dir);
        assert!(tasks.rounds().running.insert("goal/99".into()));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RunningGuard { tasks: &tasks, rid: "goal/99".into(), armed: true };
            panic!("simulated round panic");
        }));
        assert!(res.is_err());
        assert!(!tasks.rounds().running.contains("goal/99"), "RunningGuard must release running slot on panic unwind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn follow_escalation_and_notice_target_settings_drive_behavior() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-follow-esc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({
                "follow.absent_states": ["Crashed", "Parked"],
                "follow.escalate_to_lead": true,
                "follow.lead_page_grace_s": 1200,
                "follow.phone_page_grace_s": 7200,
                "follow.phone_priorities": ["P0"],
                "follow.notice_targets": ["seat-a=op-old", "seat-a=op-new"]
            })
            .to_string(),
        )
        .unwrap();
        let st = crate::settings::Settings::load(&dir).unwrap();

        // follow.absent_states + follow.lead_page_grace_s
        assert!(owner_is_absent(&st, Some("Crashed")));
        assert!(!owner_is_absent(&st, Some("Asleep")), "overridden absent_states excludes Asleep");
        assert_eq!(told_page_at(&st, 1000.0, Some("Crashed")), 1000.0);
        assert_eq!(told_page_at(&st, 1000.0, Some("Working")), 2200.0);

        // follow.phone_priorities + follow.phone_page_grace_s
        assert_eq!(
            plan_lead_escalation(&st, Some("P0"), Some("lead-a"), 1000.0),
            LeadEscalation::Scheduled { lead: Some("lead-a".into()), phone_at: Some(8200.0) }
        );
        assert_eq!(
            plan_lead_escalation(&st, Some("P1"), Some("lead-a"), 1000.0),
            LeadEscalation::Scheduled { lead: Some("lead-a".into()), phone_at: None }
        );

        // follow.notice_targets (last matching word wins; unknown target falls back with UNKNOWN note)
        assert_eq!(
            resolve_notice_target(&st, "seat-a", |t| (t == "op-new").then(|| "op-new".into())),
            ("op-new".into(), None)
        );
        assert_eq!(
            resolve_notice_target(&st, "seat-a", |_| None),
            ("seat-a".into(), Some("UNKNOWN goal-steps operator; retained for original owner."))
        );

        // follow.escalate_to_lead = false disables lead escalation
        std::fs::write(dir.join("settings.json"), json!({"follow.escalate_to_lead": false}).to_string()).unwrap();
        let st_off = crate::settings::Settings::load(&dir).unwrap();
        assert_eq!(
            plan_lead_escalation(&st_off, Some("P0"), Some("lead-a"), 1000.0),
            LeadEscalation::Disabled("follow.escalate_to_lead is off")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
