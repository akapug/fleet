use super::{ExecutionRequest, LocalProcessExecutor};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

fn kill_pid_if_present(pid_file: &Path) {
    if let Ok(text) = fs::read_to_string(pid_file) {
        if let Ok(pid) = text.trim().parse::<i32>() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

fn wait_pid(pid_file: &Path, limit: Duration) -> Option<i32> {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if let Some(pid) = fs::read_to_string(pid_file).ok().and_then(|t| t.trim().parse().ok()) {
            return Some(pid);
        }
        thread::park_timeout(Duration::from_millis(5));
    }
    None
}

fn proc_dead(pid: i32, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        let state = fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
        if matches!(state, None | Some('Z') | Some('X')) {
            return true;
        }
        thread::park_timeout(Duration::from_millis(5));
    }
    false
}

#[test]
fn prepare_checkout_bounds_stalling_git_and_kills_grandchild() {
    let dir = std::env::temp_dir().join(format!("engine-prepare-wave2-sentinel-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let bare = dir.join("bare.git");
    fs::create_dir_all(&bare).unwrap();
    fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let pid_file = dir.join("git.pid");
    let stub = dir.join("fake-git");
    fs::write(
        &stub,
        format!("#!/bin/sh\nsleep 60 & echo $! > {}\nwait\n", pid_file.display()),
    )
    .unwrap();
    let mut perms = fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&stub, perms).unwrap();
    let stub_str = stub.to_string_lossy().into_owned();

    let exec = LocalProcessExecutor::new(dir.join("results"), 1);
    let req = ExecutionRequest {
        job_id: "job-1".into(),
        attempt_id: "att-1".into(),
        host: "local".into(),
        cores: 1,
        command: vec!["true".into()],
        workdir: None,
        source_bare_dir: Some(bare),
        tip: Some("deadbeef".into()),
        env: BTreeMap::new(),
        timeout_secs: Some(1),
        memory_props: Vec::new(),
        cpu_claim: Default::default(),
        cargo_target: Default::default(),
        input: None,
        artifacts: Vec::new(),
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(exec.prepare_with_git(&req, &stub_str));
    });
    // The wait is for the result itself; the 1 s timeout inside bounds how long it takes, never the test's patience.
    let res = match crate::testwait::seen(|| rx.try_recv().ok()) {
        Some(r) => r,
        None => {
            kill_pid_if_present(&pid_file);
            let _ = fs::remove_dir_all(&dir);
            panic!("LocalProcessExecutor::prepare never ended past its 1s timeout (a wait lasts crate::testwait::HANG)");
        }
    };
    let pid = wait_pid(&pid_file, Duration::from_secs(1)).expect("grandchild pid recorded");
    let dead = proc_dead(pid, Duration::from_secs(1));
    if !dead {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    let _ = fs::remove_dir_all(&dir);
    assert!(res.is_err(), "timed-out prepare git must fail, got {res:?}");
    assert!(dead, "stalling prepare git grandchild {pid} must be killed");
}
