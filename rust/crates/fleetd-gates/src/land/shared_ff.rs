
use super::git::short;
use super::shared::{now, over};
use fleetd_infra::child::{capped, QUIET_GIT};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) const DETACHED_KEY: &str = "shared_ff.follow_detached";

const IN_FLIGHT: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "index.lock",
    "BISECT_LOG",
];

/// Git repository-selection environment variables scrubbed before running in `root`.
const SCRUB: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

const GIT_OUTPUT_MAX: usize = 4 * 1024 * 1024;
const DIAGNOSTIC_BYTES: usize = 256 * 1024;
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(5);
/// The bound of one git call of a follow, which no one waits for.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Verdict of a shared checkout fast-forward attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    Current,
    Moved,
    Refused,
}

/// Read `shared_ff.follow_detached` from fleet settings (default `true`, matching `shipped_fleet.json`).
pub(super) fn follow_detached(fleet_home: &Path) -> bool {
    let doc = super::lead::cached_settings_doc(fleet_home);
    over(&doc, DETACHED_KEY, now())
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

fn head_symbolic_short(root: &Path, timeout: Duration) -> (i32, String) {
    match fleetd_infra::revlist_cache::symbolic_ref_head_no_spawn(root) {
        Some(Some(branch)) => (0, branch),
        Some(None) => (1, String::new()),
        None => git(root, &["symbolic-ref", "--short", "-q", "HEAD"], timeout),
    }
}

fn resolve_ref_sha(root: &Path, spec: &str, timeout: Duration) -> (i32, String) {
    match fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, spec) {
        Some(sha) => (0, sha),
        None => git(root, &["rev-parse", spec], timeout),
    }
}

fn is_ancestor_cached(root: &Path, anc: &str, tip: &str, timeout: Duration) -> bool {
    fleetd_infra::revlist_cache::is_ancestor(root, anc, tip, || {
        match git(root, &["merge-base", "--is-ancestor", anc, tip], timeout).0 {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(()),
        }
    })
    .unwrap_or(false)
}

/// The folder's own remote that stands for the project: `origin`, else one with the project's URL, else the only one.
/// `listing` is what `git remote -v` says. None is added, renamed or written.
fn remote_of<'a>(listing: &'a str, url: &str) -> Option<&'a str> {
    let rows: Vec<(&str, &str)> = listing
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once('\t')?;
            Some((name, rest.split_once(" (fetch)")?.0))
        })
        .collect();
    let bare = |url: &'_ str| url.trim_end_matches('/').trim_end_matches(".git").to_owned();
    rows.iter()
        .find(|(name, _)| *name == "origin")
        .or_else(|| rows.iter().find(|(_, its)| bare(its) == bare(url)))
        .or_else(|| (rows.len() == 1).then(|| &rows[0]))
        .map(|(name, _)| *name)
}

/// The commit the folder stands at, or what git says instead.
pub(super) fn stands_at(root: &Path) -> String {
    resolve_ref_sha(root, "HEAD", FETCH_TIMEOUT).1
}

/// The project's shared folder brought up to its main after a landing. `None`: it is there, or this machine has no such
/// folder. Else the folder's HEAD and why it stayed. `Err`: main could not be fetched, which says nothing about the folder.
pub(super) fn follow(fleet_home: &Path, root: &Path, trunk: &str, url: &str) -> Result<Option<(String, String)>, String> {
    if !root.join(".git").exists() {
        return Ok(None);
    }
    let refused = |what: &str, why: &str| format!("git {what} in {}: {}", root.display(), first_line(why));
    let (rc, remotes) = git(root, &["remote", "-v"], FETCH_TIMEOUT);
    if rc != 0 {
        return Err(refused("remote", &remotes));
    }
    let Some(remote) = remote_of(&remotes, url) else {
        let why = format!("left: no remote of {} can be taken for the project's: none is named origin or has its URL, and there is not just one", root.display());
        return Ok(Some((stands_at(root), why)));
    };
    let tracking = format!("refs/remotes/{remote}/{trunk}");
    let (rc, said) = git(root, &["fetch", "-q", remote, &format!("+refs/heads/{trunk}:{tracking}")], FETCH_TIMEOUT);
    if rc != 0 {
        return Err(refused("fetch", &said));
    }
    let (rc, head) = resolve_ref_sha(root, &tracking, FETCH_TIMEOUT);
    if rc != 0 {
        return Err(refused("rev-parse", &head));
    }
    let (verdict, line) = fast_forward(root, trunk, &head, follow_detached(fleet_home), FETCH_TIMEOUT);
    Ok((verdict == Verdict::Refused).then(|| (stands_at(root), line)))
}

/// Fast-forward the shared checkout at `root` to `head` when safe, returning `(verdict, line)`
/// where `line` is the exact text printed after `shared-ff: `.
pub(super) fn fast_forward(
    root: &Path,
    branch: &str,
    head: &str,
    follow_detached: bool,
    timeout: Duration,
) -> (Verdict, String) {
    let (rc, current) = head_symbolic_short(root, timeout);
    let cur = current.trim();
    let detached = rc == 1 && cur.is_empty() && follow_detached;
    if !detached && (rc != 0 || cur != branch) {
        return (Verdict::Refused, format!("left: the shared checkout {} is not on {branch}", root.display()));
    }

    let gitdir = match fleetd_infra::revlist_cache::gitdirs_no_spawn(root) {
        Some((gd, _)) => gd,
        None => {
            let (gd_rc, gitdir_raw) = git(root, &["rev-parse", "--path-format=absolute", "--git-dir"], timeout);
            if gd_rc != 0 {
                return (Verdict::Refused, format!("left: the git dir of {} is unreadable", root.display()));
            }
            PathBuf::from(gitdir_raw.trim())
        }
    };
    let held: Vec<&str> = IN_FLIGHT.iter().copied().filter(|m| gitdir.join(m).exists()).collect();
    if !held.is_empty() {
        return (
            Verdict::Refused,
            format!("left: a git operation is in flight in {} ({})", root.display(), held.join(", ")),
        );
    }

    match tracked_dirty(root, timeout) {
        Ok(false) => {}
        Ok(true) => {
            return (Verdict::Refused, format!("left: {} has staged or unstaged tracked changes", root.display()));
        }
        Err(why) => return (Verdict::Refused, format!("left: git status refused in {}: {why}", root.display())),
    }

    let (at_rc, at_raw) = resolve_ref_sha(root, "HEAD", timeout);
    let at = at_raw.trim();
    if at_rc != 0 || at.is_empty() {
        return (
            Verdict::Refused,
            format!("left: git rev-parse HEAD refused in {}: {}", root.display(), first_line(&at_raw)),
        );
    }
    if at == head {
        return (Verdict::Current, format!("already at {}", short(head)));
    }
    if !is_ancestor_cached(root, at, head, timeout) {
        return (
            Verdict::Refused,
            format!("left: {}'s {} is not an ancestor of {}", root.display(), short(at), short(head)),
        );
    }

    // Let Git check for overwrites as part of the move, not in a separate preflight.
    let (label, (ff_rc, ff_out)) = if detached {
        (
            "checkout --detach",
            git(root, &["checkout", "-q", "--detach", "--no-overwrite-ignore", head], timeout),
        )
    } else {
        (
            "merge --ff-only",
            git(root, &["merge", "-q", "--ff-only", "--no-autostash", "--no-overwrite-ignore", head], timeout),
        )
    };
    if ff_rc != 0 {
        return (Verdict::Refused, ff_refusal(root, at, head, label, &ff_out));
    }

    let det = if detached { " (detached)" } else { "" };
    (Verdict::Moved, format!("fast-forwarded {}{det} to {}", root.display(), short(head)))
}

struct GitOut {
    rc: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

#[cfg(test)]
thread_local! {
    static SHARED_FF_GIT_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn run_git_os(
    root: &Path,
    args: &[&OsStr],
    timeout: Duration,
    max_bytes: usize,
    extra_env: &[(&str, &str)],
) -> Result<GitOut, String> {
    #[cfg(test)]
    SHARED_FF_GIT_EXECS.with(|c| c.set(c.get() + 1));
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT).arg("-C").arg(root).args(args).env("GIT_TERMINAL_PROMPT", "0");
    for key in SCRUB {
        cmd.env_remove(key);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let bound = timeout.max(Duration::from_secs(1));
    let got = capped(&mut cmd, None, bound, max_bytes).map_err(|e| e.to_string())?;
    let rc = got.code().unwrap_or(-1);
    let timed_out = !got.finished();
    Ok(GitOut {
        rc,
        stdout: got.out,
        stderr: got.err,
        timed_out,
    })
}

fn git(root: &Path, args: &[&str], timeout: Duration) -> (i32, String) {
    let os_args: Vec<&OsStr> = args.iter().map(|s| OsStr::new(*s)).collect();
    match run_git_os(root, &os_args, timeout, GIT_OUTPUT_MAX, &[]) {
        Ok(res) if res.timed_out => {
            (-1, format!("git {} ran past {}s", args.first().copied().unwrap_or(""), timeout.as_secs()))
        }
        Ok(res) => {
            let mut combined = String::from_utf8_lossy(&res.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&res.stderr));
            (res.rc, combined.trim().to_owned())
        }
        Err(why) => (-1, why),
    }
}

fn first_line(text: &str) -> &str {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no diagnostic")
}

fn tracked_dirty(root: &Path, timeout: Duration) -> Result<bool, String> {
    // QUIET_GIT disables the optional index refresh; porcelain shows both index and worktree changes.
    let args = ["status", "--porcelain", "-z", "-uno", "--no-renames", "--ignore-submodules=untracked"];
    let os_args: Vec<&OsStr> = args.iter().map(|s| OsStr::new(*s)).collect();
    let res = run_git_os(root, &os_args, timeout, GIT_OUTPUT_MAX, &[])?;
    if res.timed_out {
        return Err(format!("git status ran past {}s", timeout.as_secs()));
    }
    if res.rc != 0 {
        return Err(first_line(&String::from_utf8_lossy(&res.stderr)).to_owned());
    }
    Ok(!res.stdout.is_empty())
}

fn diagnostic_paths(root: &Path, args: &[&str]) -> Option<Vec<Vec<u8>>> {
    let os_args: Vec<&OsStr> = args.iter().map(|s| OsStr::new(*s)).collect();
    let env = [("GIT_OPTIONAL_LOCKS", "0"), ("GIT_NO_LAZY_FETCH", "1")];
    let res = run_git_os(root, &os_args, DIAGNOSTIC_TIMEOUT, DIAGNOSTIC_BYTES, &env).ok()?;
    if res.timed_out || res.rc != 0 || res.stdout.len() >= DIAGNOSTIC_BYTES {
        return None;
    }
    if res.stdout.is_empty() {
        return Some(Vec::new());
    }
    if !res.stdout.ends_with(&[0]) {
        return None;
    }
    Some(res.stdout[..res.stdout.len() - 1].split(|&b| b == 0).map(<[u8]>::to_vec).collect())
}

fn json_escape_inner(s: &str) -> String {
    match serde_json::to_string(s) {
        Ok(q) if q.len() >= 2 => q[1..q.len() - 1].to_owned(),
        _ => s.to_owned(),
    }
}

fn has_parent_in(path: &[u8], set: &HashSet<&[u8]>) -> bool {
    let mut cur = path;
    while let Some(pos) = cur.iter().rposition(|&b| b == b'/') {
        cur = &cur[..pos];
        if set.contains(cur) {
            return true;
        }
    }
    false
}

fn ff_refusal(root: &Path, before: &str, target: &str, command: &str, out: &str) -> String {
    let reason = first_line(out).as_bytes();
    let clipped = String::from_utf8_lossy(&reason[..reason.len().min(200)]);
    let ellipsis = if reason.len() > 200 { " ..." } else { "" };
    let mut line = format!("left: git {command} refused: {}{ellipsis}", json_escape_inner(&clipped));

    let Some(added) = diagnostic_paths(
        root,
        &[
            "diff-tree",
            "-r",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            "-z",
            before,
            target,
            "--",
        ],
    ) else {
        line.push_str("; untracked blocker scan incomplete (git diff-tree not fully read)");
        return line;
    };
    if added.is_empty() {
        return line;
    }
    let Some(others) = diagnostic_paths(root, &["ls-files", "--others", "--exclude-standard", "-z"]) else {
        line.push_str("; untracked blocker scan incomplete (git ls-files not fully read)");
        return line;
    };

    let additions: HashSet<&[u8]> = added.iter().map(Vec::as_slice).collect();
    let mut ordered: Vec<&[u8]> = additions.iter().copied().collect();
    ordered.sort_unstable();

    let mut shown: Vec<String> = Vec::new();
    for raw in &others {
        let path = raw.strip_suffix(b"/").unwrap_or(raw.as_slice());
        let mut prefix = Vec::with_capacity(path.len() + 1);
        prefix.extend_from_slice(path);
        prefix.push(b'/');
        let idx = match ordered.binary_search(&prefix.as_slice()) {
            Ok(i) | Err(i) => i,
        };
        let contains_addition = idx < ordered.len() && ordered[idx].starts_with(&prefix);
        if !additions.contains(path) && !contains_addition && !has_parent_in(path, &additions) {
            continue;
        }
        if shown.len() == 5 {
            shown.push("[more overlaps not shown]".to_owned());
            break;
        }
        let name = String::from_utf8_lossy(path);
        let short_name: String = name.chars().take(96).collect();
        let shortened = name.chars().count() > 96;
        let quoted = serde_json::to_string(&short_name).unwrap_or_else(|_| format!("{short_name:?}"));
        shown.push(if shortened { format!("{quoted} [path shortened]") } else { quoted });
    }
    if !shown.is_empty() {
        line.push_str("; possible untracked blockers (non-ignored overlaps with target additions): ");
        line.push_str(&shown.join(", "));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("shared-ff-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} failed to start: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Build a fixture with `work` on `main` at `base`, plus a commit `next` on a detached/lane ref
    /// (adding `next.txt` and updating `base.txt`) that is a clean fast-forward descendant of `base`.
    fn setup_repo(tag: &str) -> (PathBuf, PathBuf, String, String) {
        let root = temp_root(tag);
        let work = root.join("work");
        git(&root, &["init", "-q", "-b", "main", "work"]);
        fs::write(work.join("base.txt"), "v1\n").unwrap();
        git(&work, &["add", "base.txt"]);
        git(&work, &["commit", "-qm", "base"]);
        let base = git(&work, &["rev-parse", "HEAD"]);

        git(&work, &["checkout", "-q", "-b", "lane/next"]);
        fs::write(work.join("base.txt"), "v2\n").unwrap();
        fs::write(work.join("next.txt"), "hello\n").unwrap();
        git(&work, &["add", "base.txt", "next.txt"]);
        git(&work, &["commit", "-qm", "next"]);
        let next = git(&work, &["rev-parse", "HEAD"]);

        git(&work, &["checkout", "-q", "main"]);
        (root, work, base, next)
    }

    #[test]
    fn dirty_main_with_differing_tracked_change_leaves_untouched() {
        let (root, work, base, next) = setup_repo("dirty");
        fs::write(work.join("base.txt"), "local-edit\n").unwrap();
        let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
        assert_eq!(v, Verdict::Refused, "line={line}");
        assert_eq!(line, format!("left: {} has staged or unstaged tracked changes", work.display()));
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
        assert_eq!(fs::read_to_string(work.join("base.txt")).unwrap(), "local-edit\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn target_identical_local_edit_leaves_index_and_worktree_untouched() {
        for staged in [None, Some("v2\n"), Some("staged-edit\n")] {
            let (root, work, base, next) = setup_repo("identical");
            let path = work.join("base.txt");
            let index = work.join(".git/index");
            if let Some(contents) = staged {
                fs::write(&path, contents).unwrap();
                git(&work, &["add", "base.txt"]);
            }
            fs::write(&path, "v2\n").unwrap();
            let before = fs::read(&index).unwrap();

            let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
            assert_eq!(v, Verdict::Refused, "staged={staged:?}, line={line}");
            assert_eq!(line, format!("left: {} has staged or unstaged tracked changes", work.display()));
            assert_eq!(fs::read(&index).unwrap(), before, "staged={staged:?}");
            assert_eq!(fs::read(&path).unwrap(), b"v2\n");
            assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn non_main_branch_leaves_untouched() {
        let (root, work, base, next) = setup_repo("off-branch");
        git(&work, &["checkout", "-q", "-b", "lane/x"]);
        let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
        assert_eq!(v, Verdict::Refused, "line={line}");
        assert_eq!(line, format!("left: the shared checkout {} is not on main", work.display()));
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
        assert_eq!(git(&work, &["symbolic-ref", "--short", "HEAD"]), "lane/x");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn diverged_non_ff_main_fails_gracefully_without_resetting() {
        let (root, work, _base, next) = setup_repo("diverged");
        fs::write(work.join("local.txt"), "diverged\n").unwrap();
        git(&work, &["add", "local.txt"]);
        git(&work, &["commit", "-qm", "local diverged commit"]);
        let local_head = git(&work, &["rev-parse", "HEAD"]);

        let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
        assert_eq!(v, Verdict::Refused, "line={line}");
        assert_eq!(line, format!("left: {}'s {} is not an ancestor of {}", work.display(), &local_head[..12], &next[..12]));
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), local_head);
        assert!(work.join("local.txt").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn in_flight_git_operation_refuses_and_leaves_untouched() {
        let (root, work, base, next) = setup_repo("in-flight");
        fs::write(work.join(".git/index.lock"), "").unwrap();
        let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
        assert_eq!(v, Verdict::Refused, "line={line}");
        assert_eq!(line, format!("left: a git operation is in flight in {} (index.lock)", work.display()));
        let _ = fs::remove_file(work.join(".git/index.lock"));
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn untracked_blocker_refuses_with_diagnostic_and_leaves_untouched() {
        let (root, work, base, next) = setup_repo("untracked-blocker");
        fs::write(work.join("next.txt"), "untracked-collision\n").unwrap();
        let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
        assert_eq!(v, Verdict::Refused, "line={line}");
        assert!(line.starts_with("left: git merge --ff-only refused: "), "line={line}");
        assert!(
            line.contains(r#"possible untracked blockers (non-ignored overlaps with target additions): "next.txt""#),
            "line={line}"
        );
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
        assert_eq!(fs::read_to_string(work.join("next.txt")).unwrap(), "untracked-collision\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ignored_local_file_blocks_both_moves_without_changing_index_or_files() {
        for (detached, command) in [(false, "merge --ff-only"), (true, "checkout --detach")] {
            let (root, work, base, next) = setup_repo("ignored-local");
            if detached {
                git(&work, &["checkout", "-q", "--detach", &base]);
            }
            fs::write(work.join(".git/info/exclude"), "/next.txt\n").unwrap();
            fs::write(work.join("next.txt"), "ignored-local-work\n").unwrap();
            let index = work.join(".git/index");
            let before = fs::read(&index).unwrap();

            let (v, line) = fast_forward(&work, "main", &next, true, Duration::from_secs(30));
            assert_eq!(v, Verdict::Refused, "line={line}");
            assert!(line.starts_with(&format!("left: git {command} refused: ")), "line={line}");
            assert_eq!(fs::read(&index).unwrap(), before);
            assert_eq!(fs::read(work.join("next.txt")).unwrap(), b"ignored-local-work\n");
            assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"v1\n");
            assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
            let _ = fs::remove_dir_all(&root);
        }
    }

    /// danger: stuck: live fleetd-front spawns 8-30 git/min in shared_ff.rs:184; checking an already-current
    /// shared checkout must resolve HEAD/branch/gitdir in-process and only spawn git status (1 spawn, not 4).
    #[test]
    fn fast_forward_already_current_only_spawns_status() {
        let (root, work, base, _next) = setup_repo("current-nospawn");
        let before = SHARED_FF_GIT_EXECS.with(std::cell::Cell::get);
        let (v, line) = fast_forward(&work, "main", &base, true, Duration::from_secs(30));
        let spawns = SHARED_FF_GIT_EXECS.with(std::cell::Cell::get) - before;
        assert_eq!(v, Verdict::Current, "line={line}");
        assert_eq!(spawns, 1, "already-current fast_forward must only spawn git status, got {spawns} spawns");
        let _ = fs::remove_dir_all(&root);
    }

}
