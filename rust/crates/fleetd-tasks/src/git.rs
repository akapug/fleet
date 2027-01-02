
use fleetd_infra::child::{bounded, bounded_pipe};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

thread_local! {
    static GIT_BIN: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    #[cfg(test)]
    static THREAD_GIT_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn has_git_bin_override() -> bool {
    GIT_BIN.with(|slot| slot.borrow().is_some())
}

pub(crate) fn git_bin() -> Option<PathBuf> {
    GIT_BIN.with(|slot| slot.borrow().clone())
}

#[cfg(test)]
pub(crate) fn thread_git_execs() -> usize {
    THREAD_GIT_EXECS.with(std::cell::Cell::get)
}

/// Run `f` with this thread's `git` invocations routed to `bin` (when `Some`), restoring the prior
/// binding on return or panic. Leaves sibling threads untouched. This is the binding the estate itself sets
/// (`Settings.git_bin` through `with_scoped_bin`), so a caller that names a git here routes the read the way the
/// estate routes it, not through a hook made for one caller.
pub fn with_bin<T>(bin: Option<&Path>, f: impl FnOnce() -> T) -> T {
    let Some(bin) = bin else { return f() };
    struct Restore(Option<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            GIT_BIN.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = GIT_BIN.with(|slot| slot.borrow_mut().replace(bin.to_path_buf()));
    let _guard = Restore(prev);
    f()
}

/// Run `f` with this thread's `git` invocations routed to `explicit`, or (under `test-support`) to a
/// `FLEETD_TEST_GIT_BIN` override registered on `scope` via `fleetd_infra::scoped_env::scope_path_env`.
pub(crate) fn with_scoped_bin<T>(scope: &Path, explicit: Option<&Path>, f: impl FnOnce() -> T) -> T {
    if explicit.is_some() {
        return with_bin(explicit, f);
    }
    let mut env = std::collections::BTreeMap::new();
    fleetd_infra::scoped_env::apply(scope, &mut env);
    let scoped = env.remove("FLEETD_TEST_GIT_BIN").map(PathBuf::from);
    with_bin(scoped.as_deref(), f)
}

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

/// Default per-file read cap for direct `Git::run` / `Git::call` in-process answers (`work.git_file_bytes` default).
const DEFAULT_GIT_FILE_BYTES: usize = 64 << 20;

// Preserve the request site for child::git_callers. A cache miss inside a closure
// remains attributed to the specific cache loader, not to the common executor.
impl Git {
    #[track_caller]
    pub fn run(&self, dir: &Path, args: &[&str]) -> Ran { self.run_with(dir, args, false) }

    #[track_caller]
    pub fn run_remote(&self, dir: &Path, args: &[&str]) -> Ran { self.run_with(dir, args, true) }

    #[track_caller]
    fn run_with(&self, dir: &Path, args: &[&str], remote: bool) -> Ran {
        if !remote && !has_git_bin_override() {
            let how = How::default();
            if let Some(ran) = crate::gitfiles::answer(dir, args, how, DEFAULT_GIT_FILE_BYTES)
                .or_else(|| crate::gitfiles::answer_config_get(dir, args, how, DEFAULT_GIT_FILE_BYTES))
                .or_else(|| self.cached_merge_base(dir, args, how))
            {
                return ran;
            }
        }
        self.exec(command(dir, args, remote, std::env::var_os("GIT_CONFIG_GLOBAL").as_deref()), args, How::default())
    }

    /// A call shaped by `how`.
    #[track_caller]
    pub fn call(&self, dir: &Path, args: &[&str], how: How) -> Ran {
        if !has_git_bin_override() {
            if let Some(ran) = crate::gitfiles::answer(dir, args, how, DEFAULT_GIT_FILE_BYTES)
                .or_else(|| crate::gitfiles::answer_config_get(dir, args, how, DEFAULT_GIT_FILE_BYTES))
            {
                return ran;
            }
        }
        self.call_exec(dir, args, how)
    }

    /// Spawn `git` directly without re-checking `crate::gitfiles` (used by callers that already checked
    /// `gitfiles::answer` under their own `work.git_file_bytes` setting, including rollback `0`).
    /// Immutable commit-pair `merge-base` reads still ride `fleetd_infra::revlist_cache` (goal/12).
    #[track_caller]
    pub(crate) fn call_exec(&self, dir: &Path, args: &[&str], how: How) -> Ran {
        if !has_git_bin_override() {
            if let Some(ran) = self.cached_merge_base(dir, args, how) {
                return ran;
            }
        }
        self.spawn_call(dir, args, how)
    }

    #[track_caller]
    fn spawn_call(&self, dir: &Path, args: &[&str], how: How) -> Ran {
        let mut cmd = command(dir, args, false, std::env::var_os("GIT_CONFIG_GLOBAL").as_deref());
        if how.read { cmd.env("GIT_OPTIONAL_LOCKS", "0"); }
        for name in how.unset { cmd.env_remove(name); }
        for (name, value) in how.env { cmd.env(name, value); }
        self.exec(cmd, args, how)
    }

    /// Route two-commit `merge-base` and `merge-base --is-ancestor` queries through the shared immutable
    /// `fleetd_infra::revlist_cache` so repeated passes do not re-spawn `git` (goal/12).
    /// Declines when steering env vars, custom env/stdin, or unresolved revspecs are present; errors are never cached.
    fn cached_merge_base(&self, dir: &Path, args: &[&str], how: How) -> Option<Ran> {
        if how.stdin.is_some() || !how.env.is_empty() || has_merge_base_steering_env(how) {
            return None;
        }
        let (repo_buf, rest): (Option<PathBuf>, &[&str]) = match args {
            ["--git-dir", gd, tail @ ..] => {
                let p = Path::new(*gd);
                (Some(if p.is_absolute() { p.to_path_buf() } else { dir.join(p) }), tail)
            }
            _ => (None, args),
        };
        let repo = repo_buf.as_deref().unwrap_or(dir);
        match rest {
            ["merge-base", "--is-ancestor", a, b]
            | ["merge-base", "--is-ancestor", "--end-of-options", a, b] => {
                let a_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, a)?;
                let b_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, b)?;
                match fleetd_infra::revlist_cache::is_ancestor(repo, &a_sha, &b_sha, || {
                    let ran = self.spawn_call(dir, args, how);
                    match ran.code {
                        0 => Ok(true),
                        1 => Ok(false),
                        _ => Err(ran),
                    }
                }) {
                    Ok(true) => Some(Ran { code: 0, out: String::new(), err: String::new() }),
                    Ok(false) => Some(Ran { code: 1, out: String::new(), err: String::new() }),
                    Err(ran) => Some(ran),
                }
            }
            ["merge-base", a, b] | ["merge-base", "--end-of-options", a, b] => {
                let a_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, a)?;
                let b_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(repo, b)?;
                match fleetd_infra::revlist_cache::merge_base_oid(repo, &a_sha, &b_sha, || {
                    let ran = self.spawn_call(dir, args, how);
                    if ran.code == 0 {
                        let trimmed = ran.out.trim();
                        if crate::gitread::oid(trimmed) {
                            return Ok(Some(trimmed.to_ascii_lowercase()));
                        }
                    } else if ran.code == 1 && ran.out.trim().is_empty() {
                        return Ok(None);
                    }
                    Err(ran)
                }) {
                    Ok(Some(oid)) => Some(Ran {
                        code: 0,
                        out: if how.raw { format!("{oid}\n") } else { oid },
                        err: String::new(),
                    }),
                    Ok(None) => Some(Ran { code: 1, out: String::new(), err: String::new() }),
                    Err(ran) => Some(ran),
                }
            }
            _ => None,
        }
    }

    /// Pipe a read-only `producer` git command's stdout directly into `consumer`'s stdin via OS kernel pipe,
    /// so large diffs (e.g. `git log -p | git patch-id`) never enter the front's memory or `rchar`.
    #[track_caller]
    pub fn pipe_read(&self, dir: &Path, producer: &[&str], consumer: &[&str]) -> Ran {
        let global = std::env::var_os("GIT_CONFIG_GLOBAL");
        let mut prod = command(dir, producer, false, global.as_deref());
        prod.env("GIT_OPTIONAL_LOCKS", "0");
        let mut cons = command(dir, consumer, false, global.as_deref());
        cons.env("GIT_OPTIONAL_LOCKS", "0");
        #[cfg(test)]
        THREAD_GIT_EXECS.with(|c| c.set(c.get() + 2));
        let got = match bounded_pipe(&mut prod, &mut cons, self.timeout) {
            Ok(got) => got,
            Err(e) => return Ran { code: -1, out: String::new(), err: format!("git did not run: {e}") },
        };
        let err = match got.code() {
            Some(_) => got.err_text(),
            None => format!("git {} | {} did not finish in {}s", producer.first().unwrap_or(&""), consumer.first().unwrap_or(&""), self.timeout.as_secs()),
        };
        Ran { code: got.code().unwrap_or(-1), out: got.out_text().trim().to_owned(), err: err.trim().to_owned() }
    }

    /// Spawn `git` and return raw stdout bytes without UTF-8 lossy conversion (for binary blobs and NUL-framed output).
    #[track_caller]
    pub(crate) fn call_bytes(&self, dir: &Path, args: &[&str], how: How) -> (i32, Vec<u8>, String) {
        let mut cmd = command(dir, args, false, std::env::var_os("GIT_CONFIG_GLOBAL").as_deref());
        if how.read { cmd.env("GIT_OPTIONAL_LOCKS", "0"); }
        for name in how.unset { cmd.env_remove(name); }
        for (name, value) in how.env { cmd.env(name, value); }
        #[cfg(test)]
        THREAD_GIT_EXECS.with(|c| c.set(c.get() + 1));
        let got = match bounded(&mut cmd, how.stdin, self.timeout) {
            Ok(got) => got,
            Err(e) => return (-1, Vec::new(), format!("git did not run: {e}")),
        };
        let err = match got.code() {
            Some(_) => got.err_text(),
            None => format!("git {} did not finish in {}s", args.first().unwrap_or(&""), self.timeout.as_secs()),
        };
        (got.code().unwrap_or(-1), got.out, err.trim().to_owned())
    }

    #[track_caller]
    fn exec(&self, mut cmd: Command, args: &[&str], how: How) -> Ran {
        #[cfg(test)]
        THREAD_GIT_EXECS.with(|c| c.set(c.get() + 1));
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
    let mut cmd = GIT_BIN.with(|slot| match slot.borrow().as_deref() {
        Some(bin) => Command::new(bin),
        None => Command::new("git"),
    });
    cmd.arg("-C").arg(dir).args(args).env("GIT_TERMINAL_PROMPT", "0");
    if remote && hides_credentials(caller_global) { cmd.env_remove("GIT_CONFIG_GLOBAL"); }
    cmd
}

/// Whether a `GIT_CONFIG_GLOBAL` value is the sandbox override that hides the stored credential helper.
fn hides_credentials(value: Option<&std::ffi::OsStr>) -> bool { value.is_some_and(|v| v == "/dev/null") }

fn has_merge_base_steering_env(how: How) -> bool {
    const VARS: [&str; 8] = [
        "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_REPLACE_REF_BASE", "GIT_CEILING_DIRECTORIES",
    ];
    VARS.iter().any(|k| !how.unset.contains(k) && std::env::var_os(k).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removes_global(cmd: &Command) -> bool {
        cmd.get_envs().any(|(k, v)| k == "GIT_CONFIG_GLOBAL" && v.is_none())
    }

    /// A process's (ppid, pgrp, session) from its /proc stat line.
    fn ids(stat: &str) -> (i64, i64, i64) {
        let rest: Vec<i64> = stat.rsplit_once(") ").unwrap().1.split(' ').skip(1).take(3).map(|f| f.parse().unwrap()).collect();
        (rest[0], rest[1], rest[2])
    }

    /// Duty 8's git is spawned the posix_spawn way (fleetd_infra::child): it leads a process group of its own inside
    /// the front's session. Read from the shell git's alias starts: its parent is git, its group git's.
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

    #[test]
    fn merge_base_is_ancestor_and_oid_ride_revlist_cache_without_re_spawning_git() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let repo = std::env::temp_dir().join(format!("fleet-git-mb-cache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let git = Git { timeout: Duration::from_secs(30) };
        let run = |args: &[&str]| {
            let r = git.call(&repo, args, How { env: &[("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@t"), ("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@t")], ..How::default() });
            assert!(r.ok(), "{args:?}: {r:?}");
            r.out
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a"), "1\n").unwrap();
        run(&["add", "a"]);
        run(&["commit", "-q", "-m", "c1"]);
        let c1 = run(&["rev-parse", "HEAD"]);
        run(&["branch", "base", &c1]);
        std::fs::write(repo.join("a"), "2\n").unwrap();
        run(&["add", "a"]);
        run(&["commit", "-q", "-m", "c2"]);
        let c2 = run(&["rev-parse", "HEAD"]);

        // First is-ancestor (true) spawns once; second (OID and ref name) spawns 0.
        let b0 = thread_git_execs();
        assert_eq!(git.run(&repo, &["merge-base", "--is-ancestor", &c1, &c2]).code, 0);
        assert_eq!(thread_git_execs() - b0, 1);
        let b1 = thread_git_execs();
        assert_eq!(git.call(&repo, &["merge-base", "--is-ancestor", "--end-of-options", &c1, "HEAD"], How { read: true, ..How::default() }).code, 0);
        assert_eq!(thread_git_execs() - b1, 0, "warm is-ancestor hit must spawn 0 git processes");

        // False ancestry cached too.
        let b2 = thread_git_execs();
        assert_eq!(git.run(&repo, &["merge-base", "--is-ancestor", &c2, &c1]).code, 1);
        assert_eq!(thread_git_execs() - b2, 1);
        let b3 = thread_git_execs();
        assert_eq!(git.run(&repo, &["merge-base", "--is-ancestor", &c2, &c1]).code, 1);
        assert_eq!(thread_git_execs() - b3, 0, "warm false is-ancestor hit must spawn 0 git processes");

        // merge-base OID is symmetric and preserves raw newline mode.
        let b4 = thread_git_execs();
        let mb1 = git.call(&repo, &["merge-base", "--end-of-options", &c1, &c2], How { read: true, ..How::default() });
        assert_eq!((mb1.code, mb1.out.as_str()), (0, c1.as_str()));
        assert_eq!(thread_git_execs() - b4, 1);
        let b5 = thread_git_execs();
        let mb2 = git.call(&repo, &["merge-base", "main", "base"], How { read: true, raw: true, ..How::default() });
        assert_eq!((mb2.code, mb2.out), (0, format!("{c1}\n")));
        assert_eq!(thread_git_execs() - b5, 0, "symmetric warm merge-base hit must spawn 0 git processes");

        // Missing OID (exit 128) is never cached.
        let missing = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let b6 = thread_git_execs();
        assert_eq!(git.run(&repo, &["merge-base", "--is-ancestor", missing, &c2]).code, 128);
        assert_eq!(git.run(&repo, &["merge-base", "--is-ancestor", missing, &c2]).code, 128);
        assert_eq!(thread_git_execs() - b6, 2, "missing OID errors must never be cached");

        let _ = std::fs::remove_dir_all(&repo);
    }
}
