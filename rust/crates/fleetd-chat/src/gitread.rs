//! One git read in a checkout the caller names (gen3 parts/shaguard.py `_git`): `git -C ROOT ARGS` with the ambient GIT_*
//! selection scrubbed (gitident.scrub_git_env, keeping the discovery bounds), no system config, no optional locks, and five
//! seconds to answer on the shared bounded runner (fleetd_infra::child). -> (exit code, stdout), or (None, empty) when git
//! did not run or ran out of time. Read-only callers only: the meld quote rule's diff, the round pack's spans and stats.

use std::process::Command;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);
/// gitident.GIT_DISCOVERY_BOUNDS: the variables that stop git's upward walk, which a scrub keeps.
const KEEP: [&str; 2] = ["GIT_CEILING_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM"];

pub fn git(root: &str, args: &[&str]) -> (Option<i32>, Vec<u8>) {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root).args(args);
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("GIT_") && !KEEP.contains(&name.as_ref()) {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_OPTIONAL_LOCKS", "0");
    match fleetd_infra::child::bounded(&mut cmd, None, TIMEOUT) {
        Ok(got) if got.finished() => (got.code(), got.out),
        _ => (None, Vec::new()),
    }
}
