//! A throwaway git repo a test plants claims in, so a rule reads the system itself rather than a name:
//! [`setup_repo`] answers the sha that landed on its `origin/main` and one that did not.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A `git` on `bin_dir` that sleeps `sleep_ms` before every call, so a fact read runs out of its budget.
pub fn write_slow_git(bin_dir: &Path, sleep_ms: u64) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    let script = format!(
        "#!/bin/sh\nsleep {} </dev/null >/dev/null 2>&1\nexec '{}' \"$@\"\n",
        sleep_ms as f64 / 1000.0,
        real.display()
    );
    let wrapper = bin_dir.join("git");
    fleetd_infra::fs::replace_unsynced(&wrapper, script.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
    wrapper
}

/// One git call in the test's own identity, with the host's global config out of the way.
pub fn git(at: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(at)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repo whose `origin/main` is `on`: `on` landed there, `off` did not.
pub fn setup_repo(dir: &Path) -> (String, String) {
    git(dir, &["init", "-q"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "on-main"]);
    let on = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["remote", "add", "origin", "."]);
    git(dir, &["update-ref", "refs/remotes/origin/main", &on]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "off-main"]);
    let off = git(dir, &["rev-parse", "HEAD"]);
    (on, off)
}