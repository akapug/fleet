
use std::process::Command;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);
/// gitident.GIT_DISCOVERY_BOUNDS: the variables that stop git's upward walk, which a scrub keeps.
const KEEP: [&str; 2] = ["GIT_CEILING_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM"];

pub fn git(root: &str, args: &[&str]) -> (Option<i32>, Vec<u8>) {
    git_within(root, args, TIMEOUT)
}

/// `git -C ROOT ARGS` with `input` fed on stdin (the `cat-file --batch` shape), same env scrub,
/// bounds and timeout as [`git`]: (exit code, stdout), or (None, empty) when git did not run or
/// ran out of time. Read-only callers only, like [`git`].
pub fn git_stdin(root: &str, args: &[&str], input: &[u8]) -> (Option<i32>, Vec<u8>) {
    spawn_git_io(root, args, Some(input), None, TIMEOUT)
}

/// [`git`] with the objects of other clones readable beside ROOT's own (`objects` is a ':' list of their object folders), so
/// one process answers for a commit whichever clone holds it.
pub(crate) fn git_across(root: &str, objects: &str, args: &[&str]) -> (Option<i32>, Vec<u8>) {
    spawn_git_io(root, args, None, Some(objects), TIMEOUT)
}

/// `rev-parse <spec>` answered from the ref files with no spawn, under the same ambient-env gate
/// [`git_within`]'s no-spawn arms hold: a set `GIT_CEILING_DIRECTORIES`/`GIT_DISCOVERY_ACROSS_FILESYSTEM`
/// can move git's own discovery, so the files are trusted only when both are unset. `None` means the
/// caller spawns [`git`] exactly as before.
pub(crate) fn rev_parse_no_spawn(root: &str, spec: &str) -> Option<String> {
    if KEEP.iter().all(|k| std::env::var_os(k).is_none()) {
        fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(std::path::Path::new(root), spec)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) fn execs() -> usize {
    GITREAD_EXECS.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static GITREAD_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn is_full_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn spawn_git_within(root: &str, args: &[&str], timeout: Duration) -> (Option<i32>, Vec<u8>) {
    spawn_git_io(root, args, None, None, timeout)
}

fn spawn_git_io(root: &str, args: &[&str], stdin: Option<&[u8]>, objects: Option<&str>, timeout: Duration) -> (Option<i32>, Vec<u8>) {
    #[cfg(test)]
    GITREAD_EXECS.with(|c| c.set(c.get() + 1));
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root).args(args);
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("GIT_") && !KEEP.contains(&name.as_ref()) {
            cmd.env_remove(&k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_OPTIONAL_LOCKS", "0");
    if let Some(objects) = objects {
        cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects);
    }
    match fleetd_infra::child::bounded(&mut cmd, stdin, timeout) {
        Ok(got) if got.finished() => (got.code(), got.out),
        _ => (None, Vec::new()),
    }
}

/// The same read with the caller's own time to answer.
pub fn git_within(root: &str, args: &[&str], timeout: Duration) -> (Option<i32>, Vec<u8>) {
    if KEEP.iter().all(|k| std::env::var_os(k).is_none()) {
        let dir = std::path::Path::new(root);
        let hit: Option<String> = match args {
            ["rev-parse", "--show-toplevel"] => {
                fleetd_infra::revlist_cache::show_toplevel_no_spawn(dir)
                    .and_then(|p| p.to_str().map(|s| format!("{s}\n")))
            }
            ["rev-parse", "--absolute-git-dir"] => {
                fleetd_infra::revlist_cache::gitdirs_no_spawn(dir)
                    .and_then(|(g, _)| g.to_str().map(|s| format!("{s}\n")))
            }
            ["rev-parse", "--path-format=absolute", "--git-common-dir"] => {
                fleetd_infra::revlist_cache::gitdirs_no_spawn(dir)
                    .and_then(|(_, c)| c.to_str().map(|s| format!("{s}\n")))
            }
            ["rev-parse", "--verify", "-q" | "--quiet", spec]
                if *spec == "HEAD" || spec.starts_with("refs/") =>
            {
                fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(dir, spec)
                    .map(|sha| format!("{sha}\n"))
            }
            _ => None,
        };
        if let Some(text) = hit {
            return (Some(0), text.into_bytes());
        }
        if let ["merge-base", "--is-ancestor", anc, tip] = args {
            if is_full_oid(anc) && is_full_oid(tip) {
                return match fleetd_infra::revlist_cache::is_ancestor(dir, anc, tip, || {
                    let res = spawn_git_within(root, args, timeout);
                    match res.0 {
                        Some(0) => Ok(true),
                        Some(1) => Ok(false),
                        _ => Err(res),
                    }
                }) {
                    Ok(true) => (Some(0), Vec::new()),
                    Ok(false) => (Some(1), Vec::new()),
                    Err(res) => res,
                };
            }
        }
    }
    spawn_git_within(root, args, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: stuck: live fleetd-front spawns git rev-parse in fleetd-chat/src/gitread.rs:28;
    /// read-only rev-parse and repeat merge-base --is-ancestor on OIDs must answer without spawning git.
    #[test]
    fn gitread_rev_parse_and_repeat_ancestry_spawn_zero_git() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-chat-gitread-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(&top).unwrap();
        let top = std::fs::canonicalize(&top).unwrap();
        let sh = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&top)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(top.join("a.txt"), "1\n").unwrap();
        sh(&["add", "a.txt"]);
        sh(&["commit", "-q", "-m", "c1"]);
        let sha1 = sh(&["rev-parse", "HEAD"]);
        std::fs::write(top.join("a.txt"), "2\n").unwrap();
        sh(&["commit", "-q", "-am", "c2"]);
        let sha2 = sh(&["rev-parse", "HEAD"]);

        let root = top.to_str().unwrap();
        let before = GITREAD_EXECS.with(std::cell::Cell::get);
        assert_eq!(git(root, &["rev-parse", "--show-toplevel"]), (Some(0), format!("{root}\n").into_bytes()));
        assert_eq!(
            git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]),
            (Some(0), format!("{}\n", top.join(".git").display()).into_bytes())
        );
        assert_eq!(git(root, &["rev-parse", "--verify", "-q", "refs/heads/main"]), (Some(0), format!("{sha2}\n").into_bytes()));
        assert_eq!(GITREAD_EXECS.with(std::cell::Cell::get) - before, 0, "gitread rev-parse must spawn 0 git processes");

        assert_eq!(git(root, &["merge-base", "--is-ancestor", &sha1, &sha2]).0, Some(0));
        let after_first = GITREAD_EXECS.with(std::cell::Cell::get);
        assert_eq!(git(root, &["merge-base", "--is-ancestor", &sha1, &sha2]).0, Some(0));
        assert_eq!(GITREAD_EXECS.with(std::cell::Cell::get), after_first, "repeat OID merge-base --is-ancestor must hit cache");

        let _ = std::fs::remove_dir_all(&top);
    }
}
