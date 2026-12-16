//! Git, as duty 8 calls it: one bounded call in one directory, answering (exit code, stdout, stderr) (gen3 fabd/workverb.py
//! LeaseVerbs.git, bounded by `work.lease_git_timeout_s`; gen3 fleetd/workread_git.py NativeGit.run for the board's reads,
//! which run with `GIT_OPTIONAL_LOCKS=0` so a read never writes the index it reads). A call past its bound is killed and
//! reads as failed. The bound is the shared runner's (fleetd_infra::child), which spawns git without forking the front and
//! stops the call's whole group.

use fleetd_infra::child::bounded;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub struct Git { pub timeout: Duration }

/// One answer: exit code (-1 when git did not run or was stopped), stdout and stderr.
#[derive(Clone, Debug)]
pub struct Ran { pub code: i32, pub out: String, pub err: String }
impl Ran { pub fn ok(&self) -> bool { self.code == 0 } }

/// How one call runs beyond its argv: bytes on stdin, the output left untrimmed (a NUL-framed porcelain is judged by its
/// last byte), the board's read posture (no optional locks), variables taken out of the environment, and variables set
/// into it (`GIT_INDEX_FILE` for a lane stash's throwaway index, so the live index is never touched).
#[derive(Default, Clone, Copy)]
pub struct How<'a> {
    pub stdin: Option<&'a [u8]>, pub raw: bool, pub read: bool,
    pub unset: &'a [&'a str], pub env: &'a [(&'a str, &'a str)],
}

impl Git {
    pub fn run(&self, dir: &Path, args: &[&str]) -> Ran { self.run_with(dir, args, false) }

    /// A call that talks to a remote (the claim's trunk refresh): it reads the stored credential helper even when the
    /// caller's environment names `GIT_CONFIG_GLOBAL=/dev/null`, the sandbox override agents run git under, which hides
    /// the helper, so an https fetch fails "could not read Username" and the room is cut from a stale trunk (gen3
    /// 3c0e5aba scripts/run_judge.py `environment(origin_refresh=True)`). Config reads and writes keep the caller's.
    pub fn run_remote(&self, dir: &Path, args: &[&str]) -> Ran { self.run_with(dir, args, true) }

    fn run_with(&self, dir: &Path, args: &[&str], remote: bool) -> Ran {
        self.exec(command(dir, args, remote, std::env::var_os("GIT_CONFIG_GLOBAL").as_deref()), args, How::default())
    }

    /// A call shaped by `how`.
    pub fn call(&self, dir: &Path, args: &[&str], how: How) -> Ran {
        let mut cmd = command(dir, args, false, std::env::var_os("GIT_CONFIG_GLOBAL").as_deref());
        if how.read { cmd.env("GIT_OPTIONAL_LOCKS", "0"); }
        for name in how.unset { cmd.env_remove(name); }
        for (name, value) in how.env { cmd.env(name, value); }
        self.exec(cmd, args, how)
    }

    fn exec(&self, mut cmd: Command, args: &[&str], how: How) -> Ran {
        let got = match bounded(&mut cmd, how.stdin, self.timeout) {
            Ok(got) => got,
            Err(e) => return Ran { code: -1, out: String::new(), err: format!("git did not run: {e}") },
        };
        // A signal reads as not finishing, as a stop at the bound does (code -1 either way).
        let err = match got.code() {
            Some(_) => got.err_text(),
            None => format!("git {} did not finish in {}s", args.first().unwrap_or(&""), self.timeout.as_secs()),
        };
        let out = if how.raw { got.out_text() } else { got.out_text().trim().to_owned() };
        Ran { code: got.code().unwrap_or(-1), out, err: err.trim().to_owned() }
    }
}

/// One git call in `dir`; `remote` drops a `GIT_CONFIG_GLOBAL=/dev/null` override the caller exported (`Git::run_remote`).
fn command(dir: &Path, args: &[&str], remote: bool, caller_global: Option<&std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args).env("GIT_TERMINAL_PROMPT", "0");
    if remote && hides_credentials(caller_global) { cmd.env_remove("GIT_CONFIG_GLOBAL"); }
    cmd
}

/// Whether a `GIT_CONFIG_GLOBAL` value is the sandbox override that hides the stored credential helper.
fn hides_credentials(value: Option<&std::ffi::OsStr>) -> bool { value.is_some_and(|v| v == "/dev/null") }

#[cfg(test)]
mod tests {
    //! Gen3 3c0e5aba (tests/fleetd/test_lane_base_fresh.py): a lane's trunk refresh reads the credential helper.
    use super::*;

    fn removes_global(cmd: &Command) -> bool {
        cmd.get_envs().any(|(k, v)| k == "GIT_CONFIG_GLOBAL" && v.is_none())
    }

    /// A process's (ppid, pgrp, session) from its /proc stat line.
    fn ids(stat: &str) -> (i64, i64, i64) {
        let rest: Vec<i64> = stat.rsplit_once(") ").unwrap().1.split(' ').skip(1).take(3).map(|f| f.parse().unwrap()).collect();
        (rest[0], rest[1], rest[2])
    }

    /// 12-09 (suite_c retire red): each duty 8 git call ran the runner's pre-exec hook (setsid), which makes std fork the
    /// whole front, 40 ms p50 in a ~1 GB process, so a room retirement's ~65 calls took 4.6 s and missed its caller's
    /// bound under load. Duty 8's git is spawned the posix_spawn way (fleetd_infra::child): it leads a process group of its
    /// own inside the front's session. Read from the shell git's alias starts: its parent is git, its group git's.
    #[test]
    fn a_duty_8_git_call_leads_its_own_group_inside_the_fronts_session() {
        let said = Git { timeout: Duration::from_secs(30) }.run(Path::new("/"), &["-c", "alias.ids=!cat /proc/$$/stat", "ids"]);
        assert!(said.ok(), "{said:?}");
        let (git, group, session) = ids(&said.out);
        let own = ids(&std::fs::read_to_string("/proc/self/stat").unwrap()).2;
        assert_eq!(group, git, "git leads a process group of its own, so the deadline's group kill reaches its children");
        assert_eq!(session, own, "git stays in the front's session: a session of its own takes the pre-exec hook, a fork");
    }

    #[test]
    fn only_the_dev_null_override_hides_the_credential_helper() {
        assert!(hides_credentials(Some(std::ffi::OsStr::new("/dev/null"))));
        assert!(!hides_credentials(Some(std::ffi::OsStr::new("/home/u/.gitconfig"))));
        assert!(!hides_credentials(None));
    }

    #[test]
    fn a_remote_call_drops_the_dev_null_override_and_a_local_call_keeps_the_callers() {
        let (dir, null) = (Path::new("/"), Some(std::ffi::OsStr::new("/dev/null")));
        let fetch = ["fetch", "--quiet", "origin", "main"];
        assert!(removes_global(&command(dir, &fetch, true, null)), "the trunk fetch drops the /dev/null override");
        assert!(!removes_global(&command(dir, &["config", "--get", "x"], false, null)), "a config read keeps it");
        let own = Some(std::ffi::OsStr::new("/home/u/.gitconfig"));
        assert!(!removes_global(&command(dir, &fetch, true, own)), "a real global config is the caller's own");
        assert!(!removes_global(&command(dir, &fetch, true, None)), "nothing to drop");
    }
}
