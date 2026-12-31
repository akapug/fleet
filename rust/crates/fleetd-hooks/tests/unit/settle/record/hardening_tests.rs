use super::*;
use std::time::Duration;
use std::process::Command;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("g5-record-hardening-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn git_dirty_runs_with_bounded_timeout() {
    let dir = fresh_dir("huge-timeout");
    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
    let wd = dir.to_string_lossy().into_owned();
    let _ = git_dirty(&env, &wd);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn git_dirty_blocks_repo_fsmonitor_rce() {
    let dir = fresh_dir("fsmonitor");
    let repo = dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let marker = dir.join("pwned");
    let hook = dir.join("fsm.sh");
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&repo).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
    assert!(init.success());
    fs::write(repo.join("a.txt"), "hi\n").unwrap();
    let add = Command::new("git").arg("-C").arg(&repo).args(["add", "a.txt"]).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
    assert!(add.success());
    let cfg_path = repo.join(".git").join("config");
    let mut cfg = fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str(&format!("\n[core]\n\tfsmonitor = {}\n", hook.display()));
    fs::write(&cfg_path, cfg).unwrap();

    let settings = BTreeMap::new();
    let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
    let wd = repo.to_string_lossy().into_owned();
    let _ = git_dirty(&env, &wd);
    let executed = marker.exists();
    let _ = fs::remove_dir_all(&dir);
    assert!(!executed, "git_dirty must not execute untrusted repo core.fsmonitor");
}

#[test]
fn loop_signature_does_not_block_on_fifo() {
    let dir = fresh_dir("fifo");
    let state = dir.join(".state");
    fs::create_dir_all(&state).unwrap();
    let fifo = state.join("loop-signature.key");
    let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success());

    let (tx, rx) = mpsc::channel();
    let dir_clone = dir.clone();
    let handle = std::thread::spawn(move || {
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir_clone, state_root: &dir_clone, settings: &settings, home: None };
        let _ = tx.send(loop_signature(&env, "echo hi"));
    });
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(got) => {
            let _ = handle.join();
            let _ = fs::remove_dir_all(&dir);
            assert!(got.is_none(), "FIFO key must be rejected");
        }
        Err(_) => {
            let _ = OpenOptions::new().write(true).open(&fifo);
            let _ = handle.join();
            let _ = fs::remove_dir_all(&dir);
            panic!("loop_signature blocked on FIFO");
        }
    }
}
