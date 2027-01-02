
use fleetd_housekeeping::shared_ff::{git_process_at_work, heal_stale_lock, RefLockWatch, Lock, RECORD_NAME};
use fleetd_gates::land::git::{front_checkout, shared_ancestor_with, SHARED_SCRUB};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_no_follow, shared_target, LockGuard};
use fleetd_infra::refcheck::{valid_git_token, valid_ref_name};
use fleetd_infra::time::now_epoch as now_epoch_f64;
use fleetd_store::settings::timed;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

const RESTORE_KEY: &str = "shared_checkout.restore_seat";
const PRESERVE_REF_PREFIX: &str = "refs/preserve/shared-ff-restore-";
const LOCK_NAME: &str = "fleet-shared-ff.lock";
const IN_FLIGHT: &[&str] = &["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply", "index.lock", "BISECT_LOG"];
/// The left-over operation state `--restore` has a door out of, and only those: a merge, cherry-pick or revert the
/// seat never concluded. A rebase folder, `BISECT_LOG` and `index.lock` are not here, and stay the stop [`IN_FLIGHT`]
/// already is.
const DROPPABLE: &[&str] = &["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"];
/// Side files git writes beside a droppable operation marker (plus legacy fixture names kept for backwards compatibility).
const DROPPABLE_SIDE_FILES: &[&str] = &["MERGE_MSG", "MERGE_MODE", "SQUASH_MSG", "AUTO_MERGE", "MODE", "MSGID", "MESSAGES"];
/// What `--restore` records in `<gitdir>` when it drops a left-over marker (see [`drop_left_over_markers`]).
const RESTORE_RECORD_NAME: &str = "fleet-shared-ff.RESTORE.json";
const GIT_OUTPUT_MAX: usize = 4 * 1024 * 1024;
const FILE_READ_MAX: u64 = 4 * 1024 * 1024;
const LOCAL_TIMEOUT_S: u64 = 60;
const USAGE: &str = "usage: fleet shared-ff [--apply [--restore|--unlock]] [--repo PATH]\n\
Fast-forwards the shared checkout to origin/<shared_ff.branch> when it is on that branch with no tracked \
change, as fleetd's own timer does every shared_ff.interval_s. Bare, it fetches and says what --apply would do. \
--unlock first moves aside an index.lock older than 300s that no process holds open and no git at work there \
owns; look that nothing else is writing the checkout. \
--restore, from the seat shared_checkout.restore_seat names while its --until stands, first preserves the tracked changes under \
refs/preserve/ and resets the tracked tree to HEAD; with --repo, only a shared checkout the registry holds. \
--restore also drops a left-over MERGE_HEAD, CHERRY_PICK_HEAD or REVERT_HEAD when the index and every tracked file are \
HEAD's and no git is at work here, and records what it dropped in <gitdir>/fleet-shared-ff.RESTORE.json, taking that \
record away once the restore ends well. Files in conflict are kept too, their marks included, and the merge, pick or revert that \
left them ends. A rebase folder, BISECT_LOG, index.lock, or a left-over marker beside a tracked change with no conflict stays \
the stop it is, and says what is not clean. Exit 0 current, fast-forwarded or would; 1 refused; 3 UNKNOWN; 2 usage.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict { Current, Behind, Moved, Off, Refused, Unknown }

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Behind => "behind",
            Self::Moved => "fast-forwarded",
            Self::Off => "off",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
    fn exit_code(self) -> i32 {
        match self { Self::Current | Self::Behind | Self::Moved | Self::Off => 0, Self::Refused => 1, Self::Unknown => 3 }
    }
}

struct SharedFfSettings {
    checkout: String,
    remote: String,
    branch: String,
    fetch_timeout_s: u64,
    interval_s: i64,
    follow_detached: bool,
    rail_profile: String,
    /// Seconds an unheld `index.lock` must age before the pass calls it dead; 0 is off.
    stale_lock_s: u64,
    /// Further folders the pass keeps, once a day.
    also: Vec<String>,
}

impl Default for SharedFfSettings {
    fn default() -> Self {
        Self { checkout: String::new(), remote: "origin".into(), branch: "main".into(), fetch_timeout_s: 60, interval_s: 300, follow_detached: true, rail_profile: "rail,leak".into(), stale_lock_s: 300, also: Vec::new() }
    }
}

fn read_settings_doc(global: &Path) -> Result<Option<Value>, String> {
    let path = global.join(crate::settings::SETTINGS_FILE);
    let bytes = match read_no_follow(&path, FILE_READ_MAX, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    fleetd_infra::json::decode(&bytes).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

fn load_settings(global: &Path) -> SharedFfSettings {
    let mut out = SharedFfSettings::default();
    let Ok(Some(Value::Object(m))) = read_settings_doc(global) else { return out };
    if let Some(s) = m.get("shared_ff.checkout").and_then(Value::as_str) { out.checkout = s.to_owned(); }
    if let Some(s) = m.get("shared_ff.branch").and_then(Value::as_str).filter(|s| !s.is_empty()) { out.branch = s.to_owned(); }
    if let Some(n) = m.get("shared_ff.interval_s").and_then(Value::as_i64) { out.interval_s = n.clamp(0, 86_400); }
    if let Some(list) = m.get("shared_ff.also").and_then(Value::as_array) { out.also = list.iter().filter_map(Value::as_str).map(str::to_owned).filter(|s| !s.trim().is_empty()).collect(); }
    if let Some(s) = m.get("judge.rail_profile").and_then(Value::as_str) { out.rail_profile = s.to_owned(); }
    out
}

fn first_line(text: &str) -> &str { text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no diagnostic") }
fn short_sha(sha: &str) -> &str { sha.get(..12).unwrap_or(sha) }

fn expand_abs_path(raw: &str) -> String {
    let expanded = if raw == "~" {
        std::env::var("HOME").unwrap_or_else(|_| raw.to_owned())
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var("HOME").map(|h| format!("{}/{rest}", h.trim_end_matches('/'))).unwrap_or_else(|_| raw.to_owned())
    } else {
        raw.to_owned()
    };
    let p = Path::new(&expanded);
    if p.is_absolute() { expanded } else { std::env::current_dir().map(|c| c.join(p).to_string_lossy().into_owned()).unwrap_or(expanded) }
}

fn realpath_checked(path: &str) -> Option<String> {
    fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned())
}

struct GitRes { rc: i32, stdout: Vec<u8>, stderr: Vec<u8>, timed_out: bool, truncated: bool }

#[cfg(test)]
thread_local! {
    static SHAREDFF_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn run_git_raw(root: &str, args: &[&str], timeout_s: u64) -> Result<GitRes, String> {
    run_git_with(root, args, timeout_s, None)
}

/// `index`: the index file this one git reads and writes in place of the checkout's own.
fn run_git_with(root: &str, args: &[&str], timeout_s: u64, index: Option<&Path>) -> Result<GitRes, String> {
    #[cfg(test)]
    SHAREDFF_GIT_CALLS.with(|c| c.set(c.get() + 1));
    let got = front_checkout(Path::new(root), args, Duration::from_secs(timeout_s.max(1)), GIT_OUTPUT_MAX, index)
        .map_err(|e| e.to_string())?;
    let truncated = got.out.len() >= GIT_OUTPUT_MAX || got.err.len() >= GIT_OUTPUT_MAX;
    Ok(GitRes { rc: got.code().unwrap_or(-1), timed_out: !got.finished(), stdout: got.out, stderr: got.err, truncated })
}

fn git(root: &str, args: &[&str], timeout_s: Option<u64>) -> (i32, String) {
    let bound = timeout_s.unwrap_or(LOCAL_TIMEOUT_S);
    match run_git_raw(root, args, bound) {
        Ok(res) if res.timed_out => (-1, format!("git {} ran past {bound}s", args.first().copied().unwrap_or(""))),
        Ok(res) => {
            let mut combined = String::from_utf8_lossy(&res.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&res.stderr));
            (res.rc, combined.trim().to_owned())
        }
        Err(why) => (-1, why),
    }
}

fn resolve_checkout(settings: &SharedFfSettings, release_root: Option<&Path>) -> Option<String> {
    let named = settings.checkout.trim();
    if !named.is_empty() { return Some(expand_abs_path(named)); }
    let path = release_root?.join("artifact-manifest.json");
    let (bytes, _) = match read_no_follow(&path, FILE_READ_MAX, false) { Ok(v) => v, Err(_) => return None };
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let home = doc.get("home_repo")?.as_str()?;
    Path::new(home).is_absolute().then(|| home.to_owned())
}

/// Whether this install names no shared checkout at all: the settings read and name none, and this release's manifest, where
/// it runs from one, reads and names no home_repo. One that is named and gone, or a file that does not read, is a fault.
fn none_named(global: &Path, settings: &SharedFfSettings, release_root: Option<&Path>) -> bool {
    if read_settings_doc(global).is_err() || !settings.checkout.trim().is_empty() { return false; }
    let Some(release) = release_root else { return true };
    let manifest = read_no_follow(&release.join("artifact-manifest.json"), FILE_READ_MAX, false).ok().and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok());
    manifest.is_some_and(|doc| doc.is_object() && doc.get("home_repo").is_none_or(|home| home.is_null() || home == ""))
}

fn identity(root: &str) -> Result<String, String> {
    if let (Some(top_path), Some((gitdir_path, common_path))) = (
        fleetd_infra::revlist_cache::show_toplevel_no_spawn(Path::new(root)),
        fleetd_infra::revlist_cache::gitdirs_no_spawn(Path::new(root)),
    ) {
        if realpath_checked(root).as_deref() == Some(top_path.to_string_lossy().as_ref()) {
            if common_path == gitdir_path {
                return Ok(gitdir_path.to_string_lossy().into_owned());
            }
            let main = common_path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(format!("{root} is a linked worktree, not the shared checkout (its main checkout is {main})"));
        }
    }
    let (rc, top) = git(root, &["rev-parse", "--show-toplevel"], None);
    if rc != 0 { return Err(format!("{root} is not a git checkout: {}", first_line(&top))); }
    if realpath_checked(&top).is_none_or(|t| realpath_checked(root).as_deref() != Some(t.as_str())) {
        return Err(format!("{root} is not the top of its checkout ({top} is)"));
    }
    let (rc, common) = git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], None);
    let (rc2, gitdir) = git(root, &["rev-parse", "--path-format=absolute", "--git-dir"], None);
    if rc != 0 || rc2 != 0 { return Err(format!("git dir of {root} unreadable")); }
    let (Some(common_real), Some(gitdir_real)) = (realpath_checked(&common), realpath_checked(&gitdir)) else {
        return Err(format!("git dir of {root} cannot be resolved"));
    };
    if common_real != gitdir_real {
        let main = Path::new(&common_real).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        return Err(format!("{root} is a linked worktree, not the shared checkout (its main checkout is {main})"));
    }
    Ok(gitdir)
}

fn parse_status_paths(raw: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(raw)
        .split('\0')
        .filter_map(|c| c.get(3..).map(str::to_owned))
        .collect()
}

fn status_paths(root: &str, check_submodules: bool) -> Result<Vec<String>, String> {
    let mut args = vec!["status", "--porcelain", "-z", "-uno", "--no-renames"];
    if check_submodules { args.push("--ignore-submodules=none"); }
    let res = run_git_raw(root, &args, LOCAL_TIMEOUT_S)?;
    if res.timed_out { return Err(format!("git status ran past {LOCAL_TIMEOUT_S}s")); }
    if res.rc != 0 { return Err(first_line(&String::from_utf8_lossy(&res.stderr)).to_owned()); }
    Ok(parse_status_paths(&res.stdout))
}

fn fetched_tip(root: &str, remote: &str, branch: &str, timeout_s: u64) -> Result<String, String> {
    if !valid_git_token(remote) || !valid_ref_name(branch) {
        return Err(format!("invalid remote or branch name ({remote}/{branch})"));
    }
    let (rc, said) = git(root, &["ls-remote", "--", remote, &format!("refs/heads/{branch}")], Some(timeout_s));
    let target = if rc == 0 { said.split_whitespace().next().unwrap_or("").to_owned() } else { String::new() };
    if rc != 0 || !fleetd_infra::crypto::is_full_oid(&target) {
        return Err(format!("{remote}/{branch} is unreadable: {}", if rc != 0 { first_line(&said) } else { "no such branch" }));
    }
    fleetd_infra::trunk::past_other_fetches(
        || match git(root, &["fetch", "-q", "--", remote, branch], Some(timeout_s)) { (0, _) => Ok(()), (_, out) => Err(out) },
        || git(root, &["cat-file", "-e", &format!("{target}^{{commit}}")], None).0 == 0,
        None,
    ).map_err(|out| format!("git fetch {remote} {branch} refused: {}", first_line(&out)))?;
    Ok(target)
}

fn resolve_ref_sha(root: &str, spec: &str) -> (i32, String) {
    match fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(Path::new(root), spec) {
        Some(sha) => (0, sha),
        None => git(root, &["rev-parse", spec], None),
    }
}

fn is_ancestor_cached(root: &str, anc: &str, tip: &str) -> Result<bool, String> {
    shared_ancestor_with(Path::new(root), anc, tip, |args| git(root, args, None))
        .map_err(|why| format!("ancestry is unreadable in {root}: git merge-base: {}", first_line(&why)))
}

fn config_local_get(root: &str, key: &str) -> (i32, String) {
    let how = fleetd_tasks::git::How {
        read: true,
        unset: &SHARED_SCRUB,
        env: &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")],
        ..Default::default()
    };
    if let Some(ran) = fleetd_tasks::gitfiles::answer(Path::new(root), &["config", "--local", "--get", key], how, 64 << 20) {
        return (ran.code, ran.out);
    }
    git(root, &["config", "--local", "--get", key], None)
}

/// Prove custody from the selected remote's advertised branch tips, never a stale tracking ref alone.
fn on_remote(root: &str, remote: &str, at: &str, target: &str, timeout_s: u64) -> Result<bool, String> {
    let ancestry = is_ancestor_cached(root, at, target);
    if matches!(ancestry, Ok(true)) { return Ok(true); }
    // Even when local history is unreadable, an advertised tip can independently prove custody.
    let res = run_git_raw(root, &["ls-remote", "--heads", "--", remote], timeout_s)?;
    if res.rc != 0 || res.timed_out || res.truncated {
        return Err(format!("could not verify branch tips on {remote}: {}", first_line(&String::from_utf8_lossy(&res.stderr))));
    }
    let heads = String::from_utf8_lossy(&res.stdout);
    let mut live = HashSet::new();
    for line in heads.lines() {
        let Some((oid, name)) = line.split_once('\t') else { return Err(format!("unreadable branch tip on {remote}")); };
        if !fleetd_infra::crypto::is_full_oid(oid) || !name.starts_with("refs/heads/") { return Err(format!("unreadable branch tip on {remote}")); }
        live.insert(oid);
    }
    if live.contains(at) { return Ok(true); }
    let args = ["for-each-ref", "--format=%(objectname)", "--contains", at, &format!("refs/remotes/{remote}/")];
    let held = run_git_raw(root, &args, LOCAL_TIMEOUT_S)?;
    if held.rc != 0 || held.timed_out || held.truncated {
        return Err(format!("git for-each-ref refused: {}", first_line(&String::from_utf8_lossy(&held.stderr))));
    }
    if String::from_utf8_lossy(&held.stdout).lines().any(|oid| live.contains(oid)) { return Ok(true); }
    ancestry
}

fn in_flight(gitdir: &str, seq: bool) -> Vec<&'static str> {
    IN_FLIGHT.iter().chain(if seq { &["sequencer"][..] } else { &[] }.iter()).copied().filter(|m| fs::symlink_metadata(Path::new(gitdir).join(m)).is_ok()).collect()
}

fn head_symbolic_short(root: &str) -> (i32, String) {
    match fleetd_infra::revlist_cache::symbolic_ref_head_no_spawn(Path::new(root)) {
        Some(Some(branch)) => (0, branch),
        Some(None) => (1, String::new()),
        None => git(root, &["symbolic-ref", "--short", "-q", "HEAD"], None),
    }
}

fn still_stray(root: &str, gitdir: &str, stray: &str, at: &str) -> Option<String> {
    let (rc, cur) = head_symbolic_short(root);
    if rc != 0 || cur.trim() != stray {
        return Some(format!("HEAD moved to {}", if cur.trim().is_empty() { "a detached HEAD" } else { cur.trim() }));
    }
    let (rc, now) = resolve_ref_sha(root, "HEAD");
    if rc != 0 || now.trim() != at {
        return Some(format!("{stray} moved from {} to {}", short_sha(at), if now.trim().is_empty() { "UNKNOWN" } else { short_sha(now.trim()) }));
    }
    let held = in_flight(gitdir, true);
    if !held.is_empty() { return Some(format!("a git operation started ({})", held.join(", "))); }
    match status_paths(root, true) {
        Err(why) => Some(format!("git status stopped reading ({why})")),
        Ok(p) if !p.is_empty() => Some(format!("{} tracked change(s) appeared ({})", p.len(), p.iter().take(5).cloned().collect::<Vec<_>>().join(", "))),
        Ok(_) => None,
    }
}

fn trunk_checked_out(root: &str, full_ref: &str) -> Result<bool, String> {
    let res = run_git_raw(root, &["worktree", "list", "--porcelain", "-z"], LOCAL_TIMEOUT_S)?;
    if res.rc != 0 || res.timed_out || res.truncated || !res.stdout.starts_with(b"worktree ") {
        return Err("incomplete worktree list".into());
    }
    let needle = format!("branch {full_ref}");
    Ok(res.stdout.split(|&b| b == 0).any(|f| f == needle.as_bytes()))
}

fn return_stray_branch(root: &str, remote: &str, branch: &str, stray: &str, timeout_s: u64, apply: bool, gitdir: &str) -> (Verdict, String) {
    let held = in_flight(gitdir, true);
    if !held.is_empty() { return (Verdict::Refused, format!("left on {stray}: a git operation is in flight in {root} ({})", held.join(", "))); }
    let paths = match status_paths(root, true) {
        Ok(p) => p,
        Err(why) => return (Verdict::Refused, format!("left on {stray}: git status refused in {root}: {why}")),
    };
    if !paths.is_empty() {
        return (Verdict::Refused, format!("left on {stray}: {root} has {} tracked change(s), which a switch to {branch} could lose", paths.len()));
    }
    let target = match fetched_tip(root, remote, branch, timeout_s) {
        Ok(t) => t,
        Err(why) => return (Verdict::Refused, format!("left on {stray}: {why}")),
    };
    let (rc, at) = resolve_ref_sha(root, "HEAD");
    let at = at.trim().to_owned();
    if rc != 0 || !fleetd_infra::crypto::is_full_oid(&at) {
        return (Verdict::Refused, format!("left on {stray}: HEAD is unreadable: {}", first_line(&at)));
    }
    match on_remote(root, remote, &at, &target, timeout_s) {
        Ok(true) => {}
        Err(why) => return (Verdict::Refused, format!("left on {stray}: {why}")),
        Ok(false) => {
            return (Verdict::Refused, format!("left on {stray}: its {} is neither an ancestor of {remote}/{branch} {} nor on any branch of {remote}, so it holds work the trunk lacks", short_sha(&at), short_sha(&target)));
        }
    }
    let full_ref = format!("refs/heads/{branch}");
    let (rc, old_raw) = match fleetd_tasks::gitfiles::answer(
        Path::new(root),
        &["rev-parse", "--verify", "-q", &full_ref],
        fleetd_tasks::git::How {
            read: true,
            unset: &SHARED_SCRUB,
            env: &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")],
            ..Default::default()
        },
        64 << 20,
    ) {
        Some(ran) => (ran.code, ran.out),
        None => git(root, &["rev-parse", "--verify", "-q", &full_ref], None),
    };
    let old = if rc == 0 { old_raw.trim().to_owned() } else { String::new() };
    if !old.is_empty() {
        match is_ancestor_cached(root, &old, &target) {
            Ok(true) => {}
            Err(why) => return (Verdict::Refused, format!("left on {stray}: local {branch} {why}")),
            Ok(false) => return (Verdict::Refused, format!("left on {stray}: local {branch} {} is not an ancestor of {remote}/{branch} {}, so moving it would drop its commits", short_sha(&old), short_sha(&target))),
        }
    }
    if !apply {
        return (Verdict::Behind, format!("{root} is on {stray} {}, held by {remote}: --apply would switch it to {branch} at {remote}/{branch} {} (the {stray} ref is kept)", short_sha(&at), short_sha(&target)));
    }
    if let Some(why) = still_stray(root, gitdir, stray, &at) {
        return (Verdict::Refused, format!("left on {stray}: {why} since the first read, so nothing moved"));
    }
    match trunk_checked_out(root, &full_ref) {
        Ok(true) => return (Verdict::Refused, format!("left on {stray}: {full_ref} is checked out in another worktree; nothing moved")),
        Err(_) => return (Verdict::Refused, format!("left on {stray}: git worktree list did not prove {full_ref} was free")),
        Ok(false) => {}
    }
    let expected = if old.is_empty() { "0".repeat(target.len()) } else { old };
    let (rc, out) = git(root, &["update-ref", "-m", &format!("shared-ff: return from {stray}"), &full_ref, &target, &expected], None);
    if rc != 0 { return (Verdict::Refused, format!("left on {stray}: git update-ref {full_ref} refused: {}", first_line(&out))); }
    let (rc, out) = git(root, &["switch", "-q", "--no-guess", "--no-overwrite-ignore", "--no-recurse-submodules", branch], None);
    if rc != 0 {
        return (Verdict::Refused, format!("left on {stray}: git switch {branch} refused ({full_ref} moved to {}, the tree untouched): {}", short_sha(&target), first_line(&out)));
    }
    let carried = match status_paths(root, false) {
        Ok(p) if !p.is_empty() => format!(" {} tracked change(s) made during the switch were carried onto {branch}", p.len()),
        _ => String::new(),
    };
    (Verdict::Moved, format!("{root} returned from {stray} to {branch} at {remote}/{branch} {} (the {stray} ref is kept){carried}", short_sha(&target)))
}

/// `own`: fleet's own shared checkout, where a tracked change already equal to the target is taken along. A further
/// folder holds somebody's work there, so any tracked change keeps it.
fn fast_forward(root: &str, branch: &str, head: &str, gitdir: &str, follow_detached: bool, own: bool) -> (Verdict, String) {
    let (rc, cur) = head_symbolic_short(root);
    let detached = rc == 1 && cur.trim().is_empty() && follow_detached;
    if !detached && (rc != 0 || cur.trim() != branch) {
        return (Verdict::Refused, format!("left: the shared checkout {root} is not on {branch}"));
    }
    let held = in_flight(gitdir, false);
    if !held.is_empty() { return (Verdict::Refused, format!("left: a git operation is in flight in {root} ({})", held.join(", "))); }
    let paths = match status_paths(root, false) {
        Ok(p) => p,
        Err(why) => return (Verdict::Refused, format!("left: git status refused in {root}: {why}")),
    };
    let mut over = 0usize;
    if !paths.is_empty() {
        let mut args: Vec<&str> = vec!["diff", "--quiet", head, "--"];
        args.extend(paths.iter().map(String::as_str));
        let (drc, dout) = git(root, &args, None);
        if drc != 0 {
            let tail = if drc == 1 { String::new() } else { format!(" (git diff refused: {})", first_line(&dout)) };
            return (Verdict::Refused, format!("left: {root} has tracked changes that differ from the target{tail}"));
        }
        over = paths.len();
    }
    let (rc, at) = resolve_ref_sha(root, "HEAD");
    let at = at.trim().to_owned();
    if rc != 0 || !fleetd_infra::crypto::is_full_oid(&at) {
        return (Verdict::Refused, format!("left: {root} HEAD is unreadable: {}", first_line(&at)));
    }
    if at == head { return (Verdict::Current, format!("already at {}", short_sha(head))); }
    match is_ancestor_cached(root, &at, head) {
        Ok(true) => {}
        Err(why) => return (Verdict::Refused, format!("left: {why}")),
        Ok(false) => return (Verdict::Refused, format!("left: {root}'s {} is not an ancestor of {}", short_sha(&at), short_sha(head))),
    }
    if over > 0 && !own {
        return (Verdict::Refused, format!("left: {root} has {over} tracked change(s)"));
    }
    if over > 0 {
        let (rc, out) = git(root, &["add", "-u"], None);
        if rc != 0 { return (Verdict::Refused, format!("left: git add -u refused in {root}: {}", first_line(&out))); }
    }
    let (name, args): (&str, &[&str]) = if detached { ("checkout --detach", &["checkout", "-q", "--detach", "--no-overwrite-ignore", head]) } else { ("merge --ff-only", &["merge", "-q", "--ff-only", "--no-autostash", "--no-overwrite-ignore", head]) };
    let (rc, out) = git(root, args, None);
    if rc != 0 { return (Verdict::Refused, format!("left: git {name} refused: {}", first_line(&out))); }
    let det = if detached { " (detached)" } else { "" };
    let over_s = if over > 0 { format!(" over {over} tracked change(s) identical to the target") } else { String::new() };
    (Verdict::Moved, format!("fast-forwarded {root}{det} to {}{over_s}", short_sha(head)))
}

fn check_restore_grant(global: &Path, caller: Option<&str>) -> Option<String> {
    let Some(caller) = caller.filter(|c| !c.is_empty()) else { return Some("the caller is no proved seat".into()); };
    let Ok(Some(doc)) = read_settings_doc(global) else {
        return Some(format!("{RESTORE_KEY} holds no live --until grant (unset, unbounded, or past its deadline)"));
    };
    let view = timed::view(&fleetd_store::settings::val::from_serde(&doc), RESTORE_KEY, now_epoch_f64());
    if view.expired || view.malformed || view.until.is_none() {
        return Some(format!("{RESTORE_KEY} holds no live --until grant (unset, unbounded, or past its deadline)"));
    }
    let named = view.value.as_ref().and_then(|v| v.as_str()).unwrap_or("").trim();
    if named.is_empty() || named != caller {
        return Some(format!("{RESTORE_KEY} names {}, not {caller}", if named.is_empty() { "no seat" } else { named }));
    }
    None
}

/// The checkout's files in conflict and what each side of them was (`git ls-files -u`), none in conflict: empty.
fn conflicts(root: &str) -> Result<(Vec<String>, String), String> {
    let res = run_git_raw(root, &["ls-files", "-u", "-z"], LOCAL_TIMEOUT_S)?;
    if res.rc != 0 || res.timed_out || res.truncated { return Err(format!("the files in conflict could not be read ({})", first_line(&String::from_utf8_lossy(&res.stderr)))); }
    let said = String::from_utf8(res.stdout).map_err(|_| "a file in conflict has a name that is no UTF-8".to_owned())?;
    let mut paths: Vec<String> = said.split('\0').filter_map(|row| row.split_once('\t')).map(|(_, path)| path.to_owned()).collect();
    paths.dedup();
    Ok((paths, said.replace('\0', "\n")))
}

/// A commit that holds every tracked file as it lies, conflict marks included, and in its message what each side of a file
/// in conflict was; empty where nothing differs from HEAD. `git stash create` refuses an index with files in conflict, so
/// those are added to a copy of the index: the checkout itself is only read.
fn kept_as_it_lies(root: &str, gitdir: &str, paths: &[String], sides: &str, standing: &[&str]) -> Result<String, String> {
    let title = "shared-ff restore: tracked changes before reset --hard HEAD";
    let read = |why: &str| format!("the tracked changes could not be read ({why})");
    if paths.is_empty() {
        let (rc, kept) = git(root, &["stash", "create", title], None);
        return if rc == 0 { Ok(kept.trim().to_owned()) } else { Err(read(first_line(&kept))) };
    }
    let copy = Path::new(gitdir).join(format!("fleet-shared-ff.index.{}", std::process::id()));
    let run = |args: &[&str]| -> Result<String, String> {
        let res = run_git_with(root, args, LOCAL_TIMEOUT_S, Some(&copy)).map_err(|e| read(&e))?;
        let err = String::from_utf8_lossy(&res.stderr).into_owned();
        if res.rc != 0 || res.timed_out { return Err(read(first_line(&err))); }
        Ok(String::from_utf8_lossy(&res.stdout).trim().to_owned())
    };
    let keep = || {
        fs::copy(Path::new(gitdir).join("index"), &copy).map_err(|e| read(&e.to_string()))?;
        for some in paths.chunks(200) {
            let mut args = vec!["--literal-pathspecs", "add", "-A", "--sparse", "--"];
            args.extend(some.iter().map(String::as_str));
            run(&args)?;
        }
        // One argument holds 128 KB: of more than that the message keeps the first files.
        let cut = sides.char_indices().map(|(i, _)| i).take_while(|i| *i < 100_000).last().unwrap_or(0);
        let sides = if sides.len() > 100_000 { &sides[..cut] } else { sides };
        let open = if standing.is_empty() { String::new() } else { format!("\n\nleft open: {}", standing.join(", ")) };
        let kept = run(&["stash", "create", &format!("{title}{open}\n\nin conflict (git ls-files -u):\n{sides}")])?;
        if kept.is_empty() { return Err(read("git kept nothing of the files in conflict")); }
        Ok(kept)
    };
    let kept = keep();
    let _ = fs::remove_file(&copy);
    kept
}

fn do_restore(root: &str, gitdir: &str, branch: &str, cur: &str, detached: bool, grant: &dyn Fn() -> Option<String>) -> Result<String, String> {
    let Some(real) = realpath_checked(root) else {
        return Err(format!("{root} cannot be resolved to a physical path"));
    };
    if real != root { return Err(format!("{root} is not the checkout's physical path ({real})")); }
    if detached || cur.trim() != branch {
        return Err(format!("{root} is not on {branch} by name ({})", if cur.trim().is_empty() { "detached HEAD" } else { cur.trim() }));
    }
    if let Some(why) = grant() { return Err(why); }
    // One step of this path is the door out of a left-over operation state: the markers the step drops are gone before
    // the rest is read, so what it reads is the checkout it is about to restore.
    let (paths, sides) = conflicts(root)?;
    let mut standing = in_flight(gitdir, true);
    let (dropped, rec) = if !paths.is_empty() && standing.iter().all(|m| DROPPABLE.contains(m)) {
        // A pick, merge or revert that stopped in conflict: what lies there is kept first, and the reset ends it.
        if let Some(why) = git_process_at_work(Path::new(gitdir), Path::new("/proc")) { return Err(format!("a git may still be writing this checkout: {why}")); }
        (Vec::new(), PathBuf::new())
    } else {
        let dropped = drop_left_over_markers(root, gitdir, grant)?;
        standing = in_flight(gitdir, true);
        if !standing.is_empty() { return Err(format!("a git operation is in flight in {root} ({})", standing.join(", "))); }
        dropped
    };
    let kept = kept_as_it_lies(root, gitdir, &paths, &sides, &standing)?;
    let kept = kept.as_str();
    let note = if !kept.is_empty() {
        let pref = format!("{PRESERVE_REF_PREFIX}{}", now_epoch_f64() as u64);
        let (rc, out) = git(root, &["update-ref", &pref, kept], None);
        if rc != 0 { return Err(format!("the tracked changes could not be preserved at {pref}: {}", first_line(&out))); }
        format!("tracked changes preserved at {pref} {}", short_sha(kept))
    } else { "no tracked change to preserve".into() };
    if let Some(why) = grant() { return Err(format!("{why}; the tree was not reset ({note})")); }
    let (rc, out) = git(root, &["reset", "-q", "--hard", "HEAD"], None);
    if rc != 0 { return Err(format!("git reset --hard HEAD refused in {root} ({note}): {}", first_line(&out))); }
    let closed = if dropped.is_empty() { String::new() } else { format!("; dropped {} (recorded in {})", dropped.join(", "), rec.display()) };
    // The note stood only as the markers went, so a finished restore takes it away: left standing it refuses every
    // later left-over in this checkout ("a restore has yet to finish") until a hand removes it by hand.
    if !dropped.is_empty() {
        if let Err(e) = fs::remove_file(&rec) {
            return Err(format!("{} still stands and refuses the next restore ({e}; the markers were dropped: {})", rec.display(), dropped.join(", ")));
        }
    }
    Ok(format!("restored {root}'s tracked tree to HEAD ({note}{closed})"))
}

/// One step of `--restore`, and the only door out of a left-over operation state: when the only thing in flight is a
/// `MERGE_HEAD`, `CHERRY_PICK_HEAD` or `REVERT_HEAD` (with its `MODE`/`MSGID`/`MESSAGES` side files), the index and
/// every tracked file equal HEAD and no git is at work in the folder, the state holds nothing git would still
/// conclude. Those markers go, nothing else does, and what went is written into the note
/// (`fleet-shared-ff.RESTORE.json`) before the first is removed; the note stands through the reset and [`do_restore`]
/// takes it away once the restore ends well, so the next left-over in this checkout is not refused by a finished one.
///
/// Everything not clean stays the stop it is: a rebase folder, `BISECT_LOG`, `index.lock`, `sequencer`, a tracked
/// change, a marker of another uid or one git may still be writing (this box's process table proves it, `shared_ff`'s
/// own rule), and a note an unfinished restore left standing. An untracked file is never touched: the step reads the
/// work tree (`git status` over tracked paths only) and removes only the named files in the git folder.
fn drop_left_over_markers(root: &str, gitdir: &str, grant: &dyn Fn() -> Option<String>) -> Result<(Vec<String>, PathBuf), String> {
    let standing = in_flight(gitdir, true);
    if standing.is_empty() { return Ok((Vec::new(), PathBuf::new())); }
    if !standing.iter().all(|m| DROPPABLE.contains(m)) {
        return Err(format!("a git operation is in flight in {root} ({}): only a left-over {} is dropped, and nothing here is one", standing.join(", "), DROPPABLE.join(" or ")));
    }
    let rec = Path::new(gitdir).join(RESTORE_RECORD_NAME);
    if fs::symlink_metadata(&rec).is_ok() {
        return Err(format!("{} stands in {root}, so a restore left unfinished here (or the file is not ours to take away): nothing was dropped", rec.display()));
    }
    let uid = fleetd_infra::peer::effective_uid();
    use std::os::unix::fs::MetadataExt;
    let owned = |name: &str| fs::symlink_metadata(Path::new(gitdir).join(name)).map(|md| md.is_file() && md.uid() == uid).unwrap_or(false);
    let mut markers: Vec<PathBuf> = Vec::new();
    // fail-open-allow: the note git kept is only carried into the record for a human; an unreadable one says nothing
    // and the record still names every file the step drops.
    let mut note = match read_no_follow(&Path::new(gitdir).join("MERGE_MSG"), FILE_READ_MAX, false) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    };
    for m in &standing {
        if !owned(m) { return Err(format!("{root}'s {m} is no file of uid {uid} here: nothing was dropped")); }
        let (rc, sha) = git(root, &["rev-parse", "--verify", "--quiet", m], None);
        if rc != 0 { return Err(format!("a git operation is in flight in {root} ({m} names no commit): nothing was dropped")); }
        markers.push(Path::new(gitdir).join(*m));
        if note.trim().is_empty() { note = format!("{m} {} (the message git left beside it)", short_sha(sha.trim())); }
    }
    // Git writes the message and mode files beside the marker it is still concluding; collect each once across all
    // standing markers so shared side files are never duplicated.
    for side in DROPPABLE_SIDE_FILES {
        if owned(side) { markers.push(Path::new(gitdir).join(side)); }
    }
    let names: Vec<String> = markers.iter().map(|p| p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned()).collect();
    if let Some(why) = grant() { return Err(why); }
    match status_paths(root, true) {
        Ok(p) if !p.is_empty() => return Err(format!("{root} has {} tracked change(s) ({})", p.len(), p.iter().take(5).cloned().collect::<Vec<_>>().join(", "))),
        Ok(_) => {}
        Err(why) => return Err(format!("git status stopped reading ({why}): nothing was dropped")),
    }
    let (rc, index) = git(root, &["write-tree"], None);
    if rc != 0 { return Err(format!("the index did not read ({})", first_line(&index))); }
    let (rc, head) = git(root, &["rev-parse", "HEAD^{tree}"], None);
    if rc != 0 { return Err(format!("HEAD's tree did not read ({})", first_line(&head))); }
    if index.trim() != head.trim() { return Err(format!("{root}'s index is not HEAD: nothing was dropped")); }
    if let Some(why) = grant() { return Err(why); }
    if let Some(why) = git_process_at_work(Path::new(gitdir), Path::new("/proc")) { return Err(format!("a git may still be writing this checkout: {why}")); }
    if let Some(why) = grant() { return Err(why); }
    let said = format!("{} dropped from {}: {} (the note git kept: {})", standing.join(", "), gitdir, names.join(", "), first_line(note.trim()));
    let bytes = serde_json::to_vec_pretty(&json!({ "at": now_epoch_f64(), "said": said })).map_err(|e| e.to_string())?;
    if let Err(e) = fs::write(&rec, bytes) { return Err(format!("{} could not be written ({e}): nothing was dropped", rec.display())); }
    // Git's own door out of this state: the index and work tree it leaves the marker beside are HEAD's.
    let (rc, out) = git(root, &["read-tree", index.trim()], None);
    if rc != 0 { return Err(format!("git read-tree refused ({} records what was to be dropped): {}", rec.display(), first_line(&out))); }
    // `read-tree` clears index stat entries; refresh them so `git stash create` sees a clean stat cache.
    let _ = git(root, &["update-index", "-q", "--refresh"], None);
    for path in &markers {
        // A marker git already took away on its own way out of the state is gone, which is what this step wants.
        match fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} could not be dropped ({e}; {} records it)", path.display(), rec.display())),
            Ok(()) => {}
        }
    }
    Ok((names, rec))
}

fn declared(root: &str, remote: String, branch: String) -> (String, String) {
    let (rc_r, dr) = config_local_get(root, "fab.trunkRemote");
    let (rc_b, db) = config_local_get(root, "fab.trunkRef");
    if rc_r == 0 && rc_b == 0 {
        let (r, b) = (dr.trim(), db.trim().strip_prefix("refs/heads/").unwrap_or(db.trim()));
        if !r.is_empty() && !b.is_empty() { return (r.to_owned(), b.to_owned()); }
    }
    (remote, branch)
}

/// The physical path of every project the registry holds.
fn registered_paths(global: &Path) -> Vec<String> {
    let Ok((bytes, _)) = shared_target(&global.join("registry.json")).and_then(|p| read_no_follow(&p, FILE_READ_MAX, false)) else { return Vec::new() };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return Vec::new() };
    let Some(projects) = doc.get("projects").and_then(Value::as_object) else { return Vec::new() };
    projects.values().filter_map(|p| p.get("path").and_then(Value::as_str))
        .filter(|p| !p.is_empty())
        .filter_map(|p| realpath_checked(&expand_abs_path(p)))
        .collect()
}

fn registered_checkout(global: &Path, path: &str) -> bool {
    registered_paths(global).iter().any(|p| p == path)
}

/// The checkout the pass keeps, by its physical path: what `fleet doctor` reads the lock of.
pub(crate) fn checkout(global: &Path, release_root: Option<&Path>) -> Option<PathBuf> {
    resolve_checkout(&load_settings(global), release_root).and_then(|p| realpath_checked(&p)).map(PathBuf::from)
}

fn index_lock_stands(root: &str) -> bool {
    fs::symlink_metadata(Path::new(root).join(".git/index.lock")).is_ok()
}

/// `root`'s `index.lock` judged by housekeeping's one rule (age, then no process holding it open), and moved aside under
/// `unlock`. `root` is a checkout `trusted_checkout` passed. None: no lock, or recovery is off (`stale_lock_s` 0).
/// The pass lock admits one mover, so a second never renames the lock a git writer took after the first.
fn heal(root: &str, stale_lock_s: u64, unlock: bool) -> Option<(Lock, String)> {
    if stale_lock_s == 0 || !index_lock_stands(root) { return None; }
    let _one_mover = match unlock.then(|| LockGuard::try_exclusive(&Path::new(root).join(".git").join(LOCK_NAME))).transpose() {
        Ok(guard) => guard,
        Err(e) => return Some((Lock::Kept, format!("kept {root}'s index.lock: the pass lock was not taken: {e}"))),
    };
    heal_stale_lock(Path::new(root), stale_lock_s as f64, now_epoch_f64(), Path::new("/proc"), unlock)
}

/// The command that moves `root`'s dead lock aside. It is asked for, never a side effect: no process table proves that
/// nothing at all is writing (a writer that is no git, or on another machine).
fn unlock_command(root: &str) -> String {
    format!("`fleet shared-ff --apply --unlock --repo {root}`")
}

// Verify provenance before even reading repository-local Git configuration. Explicit
// restore still requires registration, not just the default checkout setting.
fn trusted_checkout(global: &Path, repo: &str, configured: Option<&str>) -> Result<String, String> {
    let expanded = expand_abs_path(repo);
    let path = realpath_checked(&expanded)
        .ok_or_else(|| format!("{expanded} is not a shared checkout: path cannot be resolved"))?;
    if configured.and_then(realpath_checked).as_deref() != Some(&path) && !registered_checkout(global, &path) {
        return Err(format!("{path} is not a shared checkout the registry holds"));
    }
    validate_physical_checkout(path)
}

/// The caller established membership. Reject a redirect since then, including in a parent directory.
fn validate_physical_checkout(path: String) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let physical = fs::canonicalize(&path).map_err(|e| format!("{path} is unreadable: {e}"))?;
    if physical.to_str() != Some(path.as_str()) {
        return Err(format!("{path} is not the checkout's physical path ({})", physical.display()));
    }
    let root = fs::symlink_metadata(&path).map_err(|e| format!("{path} is unreadable: {e}"))?;
    let git = fs::symlink_metadata(Path::new(&path).join(".git")).map_err(|e| format!("{path}/.git is unreadable: {e}"))?;
    let uid = fleetd_infra::peer::effective_uid();
    if !root.is_dir() || !git.is_dir() || root.uid() != uid || git.uid() != uid {
        return Err(format!("{path} and its .git must be directories owned by uid {uid}, not links"));
    }
    Ok(path)
}

fn shared_root(global: &Path, repo: &str, rail_profile: &str) -> Result<String, String> {
    let path = trusted_checkout(global, repo, None)?;
    let gitdir = identity(&path).map_err(|why| format!("{path} is not a shared checkout: {why}"))?;
    let has_lane = fs::read_dir(Path::new(&gitdir).join("worktrees")).map(|mut rd| rd.next().is_some()).unwrap_or(false);
    let (rc, profile) = config_local_get(&path, "fab.guard.profile");
    let allowed: HashSet<&str> = rail_profile.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if has_lane && rc == 0 && allowed.contains(profile.trim()) {
        Ok(path)
    } else {
        Err(format!("{path} is not a shared checkout the registry holds"))
    }
}

fn run_pass(root: Option<&str>, remote: &str, branch: &str, timeout_s: u64, apply: bool, follow_detached: bool, restore: Option<&dyn Fn() -> Option<String>>, own: bool) -> (Verdict, String) {
    if !valid_git_token(remote) || !valid_ref_name(branch) {
        return (Verdict::Refused, format!("invalid remote or branch name ({remote}/{branch})"));
    }
    let Some(root) = root.filter(|r| !r.is_empty()) else {
        return (Verdict::Refused, "no shared checkout: shared_ff.checkout is empty and this release's manifest names no home_repo".into());
    };
    if !Path::new(root).is_dir() { return (Verdict::Refused, format!("the shared checkout {root} does not exist")); }
    let gitdir = match identity(root) { Ok(g) => g, Err(why) => return (Verdict::Refused, why) };
    let rec = Path::new(&gitdir).join(RECORD_NAME);
    if fs::symlink_metadata(&rec).is_ok() { return (Verdict::Unknown, format!("a previous pass stopped part way in {root} and left {}; nothing was touched", rec.display())); }
    let idx_lock = Path::new(&gitdir).join("index.lock");
    if fs::symlink_metadata(&idx_lock).is_ok() { return (Verdict::Unknown, format!("{} is held in {root}; nothing was touched", idx_lock.display())); }
    let lock_path = Path::new(&gitdir).join(LOCK_NAME);
    let _guard = match LockGuard::try_exclusive(&lock_path) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return (Verdict::Refused, format!("another pass holds {}; this one moved nothing", lock_path.display())),
        Err(e) => return (Verdict::Refused, format!("the pass lock in {gitdir} did not open: {e}")),
    };
    let (rc, cur) = head_symbolic_short(root);
    let detached = rc == 1 && cur.trim().is_empty();
    if restore.is_some() {
        // The restore door runs on the branch it was granted on; the stray arm switches it away.
        if apply && (rc != 0 || cur.trim() != branch) {
            if let Some(why) = restore.and_then(|g| g()) {
                return (Verdict::Refused, format!("restore refused, nothing touched: {why}"));
            }
        }
    }
    if (rc != 0 || cur.trim() != branch) && !(detached && follow_detached) {
        if own && rc == 0 && !cur.trim().is_empty() {
            if apply {
                if let Some(why) = restore.and_then(|g| g()) {
                    return (Verdict::Refused, format!("restore refused, nothing touched: {why}"));
                }
            }
            return return_stray_branch(root, remote, branch, cur.trim(), timeout_s, apply, &gitdir);
        }
        return (Verdict::Refused, format!("the shared checkout {root} is not on {branch} ({}); nothing was fetched", if cur.trim().is_empty() { "detached HEAD" } else { cur.trim() }));
    }
    let mut restored = String::new();
    if apply {
        if let Some(grant) = restore {
            match do_restore(root, &gitdir, branch, &cur, detached, grant) {
                Ok(said) => restored = format!("{said}; "),
                Err(why) => return (Verdict::Refused, format!("restore refused, nothing touched: {why}")),
            }
        }
    }
    let target = match fetched_tip(root, remote, branch, timeout_s) {
        Ok(t) => t,
        Err(why) => return (Verdict::Refused, format!("{restored}{why}")),
    };
    if !apply {
        let (rc, at_owned) = match fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(Path::new(root), "HEAD") {
            Some(sha) => (0, sha),
            None => git(root, &["rev-parse", "HEAD"], None),
        };
        let at = at_owned.trim();
        if rc != 0 || !fleetd_infra::crypto::is_full_oid(at) {
            return (Verdict::Refused, format!("{restored}{root} HEAD is unreadable: {}", first_line(at)));
        }
        if at == target { return (Verdict::Current, format!("{restored}{root} is at {remote}/{branch} {}", short_sha(&target))); }
        match is_ancestor_cached(root, at, &target) {
            Ok(true) => {}
            Err(why) => return (Verdict::Refused, format!("{restored}{why}")),
            Ok(false) => return (Verdict::Refused, format!("{restored}{root}'s {} is not an ancestor of {remote}/{branch} {}", short_sha(at), short_sha(&target))),
        }
        let count_str = match fleetd_infra::revlist_cache::count_one_way(Path::new(root), at, &target, || {
            let (rc, count) = git(root, &["rev-list", "--count", &format!("{at}..{target}")], None);
            if rc == 0 {
                count.trim().parse::<u64>().map_err(|_| "git rev-list printed no count".to_owned())
            } else {
                Err("git rev-list failed".to_owned())
            }
        }) {
            Ok(n) => n.to_string(),
            Err(_) => "UNKNOWN".to_owned(),
        };
        return (Verdict::Behind, format!("{restored}{root} is {count_str} commit(s) behind {remote}/{branch} {}: --apply would fast-forward it", short_sha(&target)));
    }
    let (v, line) = fast_forward(root, branch, &target, &gitdir, follow_detached, own);
    (v, format!("{restored}{line}"))
}

/// Who hears about the further folders: whoever wrote their list last, as the settings ledger has it.
fn last_writer_of_also(global: &Path) -> Option<String> {
    let product = fleetd_store::settings::products::Product::fleet(global, None, fleetd_store::settings::catalog::Catalog::shipped_fleet_arc());
    let rows: Value = serde_json::from_str(product.history_lines_json(Some("shared_ff.also"), Some(1)).first()?).ok()?;
    rows.get(0)?.get("who")?.as_str().filter(|who| !who.is_empty()).map(str::to_owned)
}

/// One folder of `shared_ff.also`. -> (verdict, line, the upstream commit as far as it is known).
fn look_further(folder: String, timeout_s: u64) -> (Verdict, String, String) {
    // A link to the folder is the folder: the setting's word is taken by where it leads.
    let root = match validate_physical_checkout(realpath_checked(&folder).unwrap_or(folder)) {
        Ok(root) => root,
        Err(why) => return (Verdict::Refused, why, "unreadable".into()),
    };
    let (_, cur) = head_symbolic_short(&root);
    let cur = cur.trim();
    let follows = |key: &str| Some(config_local_get(&root, &format!("branch.{cur}.{key}"))).filter(|(rc, v)| *rc == 0 && !v.trim().is_empty()).map(|(_, v)| v.trim().to_owned());
    let (Some(remote), Some(merge)) = (follows("remote"), follows("merge")) else {
        return (Verdict::Refused, format!("left: {root} is on {}, which follows no remote branch", if cur.is_empty() { "no branch" } else { cur }), cur.to_owned());
    };
    let branch = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
    let (verdict, line) = if cur == branch {
        run_pass(Some(&root), &remote, branch, timeout_s, true, false, None, false)
    } else {
        (Verdict::Refused, format!("left: {root} is on {cur}, which follows {remote}/{branch}, a branch of another name"))
    };
    let (rc, tip) = resolve_ref_sha(&root, &format!("refs/remotes/{remote}/{branch}"));
    (verdict, line, if rc == 0 { tip.trim().to_owned() } else { "unread".into() })
}

pub(crate) struct SharedFfPass { global: PathBuf, release_root: Option<PathBuf>, lock: Mutex<()> }

impl SharedFfPass {
    pub(crate) fn new(global: PathBuf, release_root: Option<PathBuf>) -> Self {
        Self { global, release_root, lock: Mutex::new(()) }
    }

    pub(crate) fn run(&self, apply: bool, unlock: bool, repo: Option<&str>, restore: Option<&dyn Fn() -> Option<String>>) -> (Verdict, String) {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let s = load_settings(&self.global);
        let configured = resolve_checkout(&s, self.release_root.as_deref());
        if repo.is_none() && configured.is_none() && restore.is_none() && !unlock && none_named(&self.global, &s, self.release_root.as_deref()) {
            return (Verdict::Off, "no shared checkout is set up (shared_ff.checkout names none)".into());
        }
        let root = match repo.or(configured.as_deref()) {
            Some(r) => match trusted_checkout(&self.global, r, configured.as_deref()) {
                // Do not canonicalize away the physical-path check in do_restore.
                Ok(path) if restore.is_some() && path != r => return (Verdict::Refused, format!("{r} is not the checkout's physical path ({path})")),
                Ok(path) => Some(path),
                Err(why) => return (Verdict::Refused, why),
            },
            None => None,
        };
        let (remote, branch) = match root.as_deref() {
            Some(r) => declared(r, s.remote, s.branch),
            None => (s.remote, s.branch),
        };
        let healed = root.as_deref().and_then(|r| heal(r, s.stale_lock_s, unlock));
        let (verdict, line) = run_pass(root.as_deref(), &remote, &branch, s.fetch_timeout_s, apply, s.follow_detached, restore, true);
        match healed {
            None => (verdict, line),
            Some((Lock::Moved, said)) => (verdict, format!("{said}; {line}")),
            Some((Lock::Stale, said)) => (verdict, format!("{line}; {said}: {}", unlock_command(root.as_deref().unwrap_or("")))),
            Some((_, said)) => (verdict, format!("{line}; {said}")),
        }
    }

    /// The same pass over each folder of `shared_ff.also`, on what its checked out branch follows. None is switched to
    /// another branch or restored. -> (line, key) for each one left as it is: the key holds the upstream commit, so the
    /// keyed row is written once for each.
    fn further(&self) -> Vec<(String, String)> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let s = load_settings(&self.global);
        let left: Vec<(String, String)> = s.also.iter().filter_map(|folder| {
            let (verdict, line, tip) = look_further(expand_abs_path(folder), s.fetch_timeout_s);
            matches!(verdict, Verdict::Refused | Verdict::Unknown).then(|| (format!("shared_ff.also {folder} {}: {line}", verdict.as_str()), format!("shared-ff-also:{folder}:{tip}")))
        }).collect();
        if left.is_empty() { return left; }
        let owner = last_writer_of_also(&self.global);
        left.into_iter().map(|(line, key)| (owner.as_ref().map_or_else(|| line.clone(), |o| format!("@{o} {line}")), key)).collect()
    }

    /// The dead locks the timer names: in the pass's own checkout and every other shared checkout the registry holds. Only a
    /// checkout with a lock standing is judged, so a quiet pass starts no git. -> (line, key), the same for one lock each pass.
    fn dead_locks(&self) -> Vec<(String, String)> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let s = load_settings(&self.global);
        let own = resolve_checkout(&s, self.release_root.as_deref());
        let mut roots: Vec<String> = own.as_deref().and_then(|r| trusted_checkout(&self.global, r, Some(r)).ok()).into_iter().collect();
        if s.stale_lock_s > 0 {
            for path in registered_paths(&self.global) {
                if roots.contains(&path) || !index_lock_stands(&path) { continue; }
                match shared_root(&self.global, &path, &s.rail_profile) {
                    Ok(top) => roots.push(top),
                    Err(why) => eprintln!("fleetd: shared-ff: no lock read: {why}"),
                }
            }
        }
        let out = roots.iter().filter_map(|root| {
            use std::os::unix::fs::MetadataExt;
            let (Lock::Stale, _) = heal(root, s.stale_lock_s, false)? else { return None };
            let lock = fs::symlink_metadata(Path::new(root).join(".git/index.lock")).ok()?;
            let line = format!(
                "{root}'s index.lock looks dead: past 300s, no process has it open and no git is at work there. Nothing can write that checkout until it goes. If nobody is writing it, {} moves it aside",
                unlock_command(root)
            );
            Some((line, format!("shared-ff-dead-lock:{root}:{}:{}.{}", lock.ino(), lock.ctime(), lock.ctime_nsec())))
        }).collect();
        out
    }

    pub(crate) fn answer(&self, args: &[String], caller: Option<&str>) -> CliAnswer {
        let (mut apply, mut restore, mut unlock, mut repo, mut i) = (false, false, false, None::<String>, 0);
        while i < args.len() {
            match args[i].as_str() {
                "-h" | "--help" => return CliAnswer::out(0, vec![USAGE.to_owned()]),
                "--apply" => apply = true,
                "--restore" => restore = true,
                "--unlock" => unlock = true,
                "--repo" if i + 1 < args.len() => { i += 1; repo = Some(args[i].clone()); }
                w if w.starts_with("--repo=") => repo = Some(w["--repo=".len()..].to_owned()),
                other => return CliAnswer { lines: Vec::new(), notes: vec![format!("fleet shared-ff: {} is not taken here", crate::settings::py_str(other)), USAGE.to_owned()], rc: 2 },
            }
            i += 1;
        }
        if unlock && (!apply || restore) {
            return CliAnswer { lines: Vec::new(), notes: vec!["fleet shared-ff: --unlock moves a lock file, so it runs only with --apply, and never with --restore".into(), USAGE.to_owned()], rc: 2 };
        }
        if restore {
            if !apply {
                return CliAnswer { lines: Vec::new(), notes: vec!["fleet shared-ff: --restore resets the tracked tree, so it runs only with --apply".into(), USAGE.to_owned()], rc: 2 };
            }
            if let Some(ref r) = repo {
                match shared_root(&self.global, r, &load_settings(&self.global).rail_profile) {
                    Ok(top) => repo = Some(top),
                    Err(why) => return CliAnswer::out(Verdict::Refused.exit_code(), vec![format!("shared-ff refused: restore refused, nothing touched: {why}")]),
                }
            }
            if let Some(why) = check_restore_grant(&self.global, caller) {
                return CliAnswer::out(Verdict::Refused.exit_code(), vec![format!("shared-ff refused: restore refused, nothing touched: {why}")]);
            }
        }
        let (g, c) = (self.global.clone(), caller.map(str::to_owned));
        let grant_fn = move || check_restore_grant(&g, c.as_deref());
        let grant: Option<&dyn Fn() -> Option<String>> = restore.then_some(&grant_fn as &dyn Fn() -> Option<String>);
        let (verdict, line) = self.run(apply, unlock, repo.as_deref(), grant);
        CliAnswer::out(verdict.exit_code(), vec![format!("shared-ff {}: {line}", verdict.as_str())])
    }
}

pub(crate) const PASS: &str = "timer:pass:shared-ff";
pub(crate) const PASS_DOC: &str = "fast-forward the shared checkout every shared_ff.interval_s";
/// How often the folders of `shared_ff.also` are looked at.
const ALSO_EVERY: Duration = Duration::from_secs(86_400);
const FLOOR_S: u64 = 60;

/// The first pass's delay after start: `min(shared_ff.interval_s, 300)` seconds (300 s when interval is 0 or default).
const DEFAULT_FIRST_S: u64 = 300;

pub(crate) fn first(global: &Path) -> Duration {
    let interval_s = load_settings(global).interval_s;
    Duration::from_secs(if interval_s > 0 { (interval_s as u64).min(DEFAULT_FIRST_S) } else { DEFAULT_FIRST_S })
}

/// The machine sender of a dead lock's row: the registered name for word on the shared checkout.
pub(crate) const SENDER: &str = "checkout-watch";

/// Each ref-lock beat discovers the current checkouts and locks afresh. Only the first look's evidence about
/// possible holders survives to the next beat, when the watch can judge an unchanged lock.
pub(crate) const REF_LOCK_PASS: &str = "timer:pass:shared-ff-ref-locks";
pub(crate) const REF_LOCK_PASS_DOC: &str = "move a left-over ref lock of any shared checkout aside within 5 minutes";

/// One registry snapshot per ref-lock beat, with the configured checkout first.
fn shared_checkouts(global: &Path, release_root: Option<&Path>) -> Vec<String> {
    let own = resolve_checkout(&load_settings(global), release_root)
        .and_then(|r| realpath_checked(&r))
        .and_then(|path| validate_physical_checkout(path).ok());
    let mut seen: HashSet<String> = own.iter().cloned().collect();
    let mut roots: Vec<String> = own.into_iter().collect();
    for path in registered_paths(global) {
        if !seen.insert(path.clone()) { continue; }
        match validate_physical_checkout(path) {
            Ok(top) => roots.push(top),
            Err(why) => eprintln!("fleetd: shared-ff: no ref lock read: {why}"),
        }
    }
    roots
}

/// Tells the fleet one dead lock: (text, key).
pub(crate) type Tell = Box<dyn Fn(&str, &str) + Send>;

pub(crate) struct Tick {
    global: PathBuf,
    pass: SharedFfPass,
    tell: Tell,
    also_due: Option<std::time::Instant>,
}

impl Tick {
    pub(crate) fn new(global: &Path, release_root: Option<PathBuf>, tell: Tell) -> Tick {
        Tick { global: global.to_path_buf(), pass: SharedFfPass::new(global.to_path_buf(), release_root), tell, also_due: None }
    }
}

impl fleetd_bones::clock::Body for Tick {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        use fleetd_bones::clock::Outcome;
        let interval = load_settings(&self.global).interval_s;
        ctx.wake_in(Duration::from_secs(if interval > 0 { interval as u64 } else { FLOOR_S }));
        if interval <= 0 {
            return Outcome::Unchanged;
        }
        for (line, key) in self.pass.dead_locks() {
            (self.tell)(&line, &key);
        }
        let outcome = match self.pass.run(true, false, None, None) {
            (Verdict::Moved, _) => Outcome::Changed,
            (Verdict::Refused | Verdict::Unknown, line) => Outcome::Failed(line),
            _ => Outcome::Unchanged,
        };
        // After the shared checkout, and out of this run's outcome: a copy that is behind is no fault of that checkout.
        if self.also_due.is_none_or(|due| std::time::Instant::now() >= due) {
            self.also_due = Some(std::time::Instant::now() + ALSO_EVERY);
            for (line, key) in self.pass.further() {
                (self.tell)(&line, &key);
            }
        }
        outcome
    }
}

/// The ref-lock beat on the clock: one look per shared checkout of the registry, all projects. The locks the two looks
/// judge dead are moved aside and told once; the beat holds the memory itself, so `SharedFfPass` carries none and its
/// own lock is taken by one call at a time (a `std::sync::Mutex` is not taken twice by one thread).
pub(crate) struct RefLockTick {
    global: PathBuf,
    release_root: Option<PathBuf>,
    watch: RefLockWatch,
    lock: Mutex<()>,
    tell: Tell,
}

impl RefLockTick {
    pub(crate) fn new(global: &Path, release_root: Option<PathBuf>, tell: Tell) -> RefLockTick {
        RefLockTick { global: global.to_path_buf(), release_root, watch: RefLockWatch::new(), lock: Mutex::new(()), tell }
    }

    /// One look over every shared checkout: -> (line, key) per lock moved aside.
    fn run_looks(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> Vec<(String, String)> {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let now_s = now_epoch_f64();
        let checkouts = ctx.time_part("checkouts", || shared_checkouts(&self.global, self.release_root.as_deref()));
        let moved = checkouts
            .iter()
            .flat_map(|root| self.watch.look(Path::new(root), now_s, Path::new("/proc")))
            .collect::<Vec<_>>();
        for (part, spent) in self.watch.take_spent() {
            ctx.note_part(part, &spent);
        }
        moved
    }
}

impl fleetd_bones::clock::Body for RefLockTick {
    fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
        use fleetd_bones::clock::Outcome;
        ctx.wake_in(Duration::from_secs(fleetd_housekeeping::shared_ff::REF_LOCK_BEAT_S));
        let moved = self.run_looks(ctx);
        for (line, key) in &moved {
            (self.tell)(line, key);
        }
        if moved.is_empty() { Outcome::Unchanged } else { Outcome::Changed }
    }
}

#[cfg(test)]
mod security_audit7_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::os::unix::fs::PermissionsExt;

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn sharedff_refuses_unreadable_ancestry_without_claiming_divergence() {
        let dir = super::hardening_tests::temp_dir("ancestry");
        let root = dir.to_str().unwrap();
        git_ok(&dir, &["init", "-q", "-b", "main"]);
        git_ok(&dir, &["commit", "--allow-empty", "-q", "-m", "first"]);
        let (_, first) = resolve_ref_sha(root, "HEAD");
        git_ok(&dir, &["commit", "--allow-empty", "-q", "-m", "second"]);
        let (_, at) = resolve_ref_sha(root, "HEAD");
        let gitdir = identity(root).unwrap();
        let missing = "1".repeat(at.len());
        let negative = fast_forward(root, "main", &first, &gitdir, false, true);
        let unknown = fast_forward(root, "main", &missing, &gitdir, false, true);
        assert_eq!(on_remote(root, ".", &at, &missing, 10), Ok(true));
        assert!(on_remote(root, "./absent", &at, &first, 10).is_err());
        assert!(on_remote(root, ".", &first, &missing, 10).is_err());
        git_ok(&dir, &["update-ref", "refs/remotes/origin/main", &at]);
        git_ok(&dir, &["remote", "add", "origin", "."]);
        assert_eq!(on_remote(root, "origin", &first, &missing, 10), Ok(true));
        let after = resolve_ref_sha(root, "HEAD");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(after, (0, at));
        assert_eq!(negative.0, Verdict::Refused);
        assert!(negative.1.contains("not an ancestor"), "{negative:?}");
        assert_eq!(unknown.0, Verdict::Refused);
        assert!(unknown.1.contains("ancestry is unreadable") && !unknown.1.contains("not an ancestor"), "{unknown:?}");
    }

    #[test]
    fn a_further_folder_moves_only_when_clean_and_says_why_it_stays() {
        let dir = fs::canonicalize(super::hardening_tests::temp_dir("further")).unwrap();
        let theirs = dir.join("theirs");
        fs::create_dir_all(&theirs).unwrap();
        let commit = |at: &Path, file: &str, body: &str| {
            fs::write(at.join(file), body).unwrap();
            git_ok(at, &["add", file]);
            git_ok(at, &["commit", "-q", "-m", file]);
        };
        git_ok(&theirs, &["init", "-q", "-b", "main"]);
        commit(&theirs, "one", "1");
        let names = ["clean", "edited", "same", "ahead", "topic", "mute"];
        for name in names {
            git_ok(&dir, &["clone", "-q", "theirs", name]);
        }
        fs::write(dir.join("edited/one"), "ours").unwrap();
        fs::write(dir.join("same/one"), "2").unwrap();
        commit(&dir.join("ahead"), "mine", "ours");
        git_ok(&dir.join("topic"), &["switch", "-q", "--track", "-c", "topic", "origin/main"]);
        git_ok(&dir.join("mute"), &["remote", "set-url", "origin", "./nowhere"]);
        // The list names the clean one by a link to it.
        std::os::unix::fs::symlink(dir.join("clean"), dir.join("link")).unwrap();
        commit(&theirs, "one", "2");
        let head = |name: &str| resolve_ref_sha(dir.join(name).to_str().unwrap(), "HEAD").1.trim().to_owned();
        let before: Vec<String> = names.iter().map(|n| head(n)).collect();
        let global = dir.join("global");
        fs::create_dir_all(&global).unwrap();
        let folders: Vec<String> = ["link", "edited", "same", "ahead", "topic", "mute", "gone"].iter().map(|n| dir.join(n).to_string_lossy().into_owned()).collect();
        fs::write(global.join(crate::settings::SETTINGS_FILE), json!({ "shared_ff.also": folders }).to_string()).unwrap();
        fs::write(global.join("settings-changes.jsonl"), r#"{"ts":"2026-12-31T00:00:00Z","product":"fleet","op":"set","key":"shared_ff.also","who":"keeper","why":"test"}"#).unwrap();
        let pass = SharedFfPass::new(global, None);

        let told = pass.further();
        assert_eq!(head("clean"), head("theirs"), "{told:?}");
        assert_eq!(names.iter().skip(1).map(|n| head(n)).collect::<Vec<_>>(), before[1..]);
        assert_eq!(head_symbolic_short(dir.join("topic").to_str().unwrap()).1.trim(), "topic");
        assert_eq!(fs::read_to_string(dir.join("edited/one")).unwrap(), "ours");
        let said: Vec<&str> = told.iter().map(|(line, _)| line.as_str()).collect();
        for (at, words) in ["tracked changes that differ", "1 tracked change", "not an ancestor", "another name", "nowhere", "No such file"].iter().zip(["edited", "same", "ahead", "topic", "mute", "gone"]).map(|(w, at)| (at, *w)) {
            assert!(said.iter().any(|l| l.starts_with("@keeper ") && l.contains(at) && l.contains(words)), "{at}: {words}: {said:?}");
        }
        assert_eq!(said.len(), 6, "{said:?}");
        assert_eq!(pass.further(), told, "the same key each time, so each row is written once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dead_locks_answers_rather_than_taking_its_lock_twice() {
        let dir = super::hardening_tests::temp_dir("dead-locks-once");
        let global = dir.join("global");
        fs::create_dir_all(&global).unwrap();
        let checkout = dir.join("shared");
        fs::create_dir_all(&checkout).unwrap();
        git_ok(&checkout, &["init", "-q", "-b", "main"]);
        git_ok(&checkout, &["commit", "--allow-empty", "-q", "-m", "first"]);
        fs::write(
            global.join("registry.json"),
            serde_json::json!({"projects": {"shared": {"path": checkout}}}).to_string(),
        )
        .unwrap();
        let pass = SharedFfPass::new(global, None);
        let told = pass.dead_locks();
        assert!(told.is_empty(), "no index.lock stands here: {told:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit7_sharedff_rejects_git_option_injection_and_fsmonitor_rce() {
        let root = std::env::temp_dir().join(format!(
            "audit7-sharedff-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("global");
        let repo_opt = root.join("repo-opt");
        let repo_fsm = root.join("repo-fsm");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&repo_opt).unwrap();
        fs::create_dir_all(&repo_fsm).unwrap();

        // Vector A: option injection via fab.trunkRemote = --upload-pack=...
        git_ok(&repo_opt, &["init", "-b", "main"]);
        fs::write(repo_opt.join("a.txt"), "hi\n").unwrap();
        git_ok(&repo_opt, &["add", "a.txt"]);
        git_ok(&repo_opt, &["commit", "-m", "init"]);
        let marker_opt = root.join("pwn-opt");
        let evil_remote = format!("--upload-pack=touch {}", marker_opt.display());
        git_ok(&repo_opt, &["config", "--local", "fab.trunkRemote", &evil_remote]);
        git_ok(&repo_opt, &["config", "--local", "fab.trunkRef", "refs/heads/main"]);

        // Reach the Git-specific checks, not just the earlier registration refusal.
        let registry = serde_json::json!({"projects": {"option": {"path": repo_opt}, "monitor": {"path": repo_fsm}}});
        fs::write(global.join("registry.json"), registry.to_string()).unwrap();
        let pass = SharedFfPass::new(global.clone(), None);
        let ans = pass.answer(
            &["--repo".to_string(), repo_opt.to_string_lossy().into_owned()],
            None,
        );
        assert!(
            !marker_opt.exists(),
            "git ls-remote option injection executed --upload-pack command!"
        );
        assert_ne!(ans.rc, 0, "malicious remote option must be refused: {ans:?}");
        assert!(ans.lines[0].contains("invalid remote or branch name"), "{ans:?}");

        // Vector B: untrusted core.fsmonitor RCE via --repo pointing to attacker repo
        git_ok(&repo_fsm, &["init", "-b", "main"]);
        fs::write(repo_fsm.join("a.txt"), "hi\n").unwrap();
        git_ok(&repo_fsm, &["add", "a.txt"]);
        git_ok(&repo_fsm, &["commit", "-m", "init"]);
        git_ok(&repo_fsm, &["checkout", "-b", "stray"]);
        let marker_fsm = root.join("pwn-fsm");
        let hook_script = root.join("fsm.sh");
        fs::write(
            &hook_script,
            format!("#!/bin/sh\ntouch {}\nexit 0\n", marker_fsm.display()),
        )
        .unwrap();
        fs::set_permissions(&hook_script, fs::Permissions::from_mode(0o755)).unwrap();
        git_ok(&repo_fsm, &["config", "--local", "core.fsmonitor", hook_script.to_str().unwrap()]);

        let _ = pass.answer(
            &["--repo".to_string(), repo_fsm.to_string_lossy().into_owned()],
            None,
        );
        assert!(
            !marker_fsm.exists(),
            "core.fsmonitor from untrusted --repo executed arbitrary script!"
        );

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::os::unix::fs::symlink;

    #[test]
    fn a_shared_checkout_fetch_beaten_to_the_ref_still_answers_the_remotes_tip() {
        let root = temp_dir("race");
        let (home, new) = fleetd_infra::trunk::beaten_clone(&root);
        assert_eq!(fetched_tip(home.to_str().unwrap(), "origin", "main", 60), Ok(new));
        let _ = fs::remove_dir_all(&root);
    }

    pub(super) fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hardening-sharedff-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // danger: lost-data: a second look must not move a lock in a checkout the registry dropped.
    #[test]
    fn ref_beat_observes_same_size_registry_replacement() {
        let global = temp_dir("registry-replacement").canonicalize().unwrap();
        let registry = global.join("registry.json");
        let next = global.join("next");
        for name in ["old", "new"] {
            let checkout = global.join(name);
            fs::create_dir_all(checkout.join(".git")).unwrap();
            let doc = serde_json::json!({"projects": {"app": {"path": checkout}}});
            fs::write(&next, doc.to_string()).unwrap();
            fs::File::open(&next).unwrap().set_modified(UNIX_EPOCH).unwrap();
            fs::rename(&next, &registry).unwrap();
            assert_eq!(shared_checkouts(&global, None), [checkout.to_str().unwrap()]);
        }
        let _ = fs::remove_dir_all(global);
    }

    // danger: reached-people: a checkout that is gone, or a file that does not read, is told as "never set up".
    #[test]
    fn only_an_install_that_names_no_checkout_is_off() {
        let global = temp_dir("none-named");
        let release = global.join("release");
        fs::create_dir_all(&release).unwrap();
        let run = || SharedFfPass::new(global.clone(), Some(release.clone())).run(true, false, None, None).0;
        let manifest = |text: &str| fs::write(release.join("artifact-manifest.json"), text).unwrap();
        assert!(matches!(run(), Verdict::Refused), "no manifest reads");
        manifest(r#"{"schema": 1}"#);
        assert!(matches!(run(), Verdict::Off));
        manifest(&serde_json::json!({"home_repo": global.join("gone")}).to_string());
        assert!(matches!(run(), Verdict::Refused), "the release's checkout is gone");
        manifest(r#"{"schema": 1}"#);
        fs::write(global.join("settings.json"), serde_json::json!({"shared_ff.checkout": global.join("gone")}).to_string()).unwrap();
        assert!(matches!(run(), Verdict::Refused), "the named checkout is gone");
        fs::write(global.join("settings.json"), "not json").unwrap();
        assert!(matches!(run(), Verdict::Refused), "what the settings name is not known");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn checkout_provenance_precedes_git_for_an_explicit_repo_and_restore() {
        let global = temp_dir("provenance");
        let repo = global.join("unregistered");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let path = repo.to_str().unwrap();
        let pass = SharedFfPass::new(global.clone(), None);
        let before = SHAREDFF_GIT_CALLS.with(std::cell::Cell::get);
        let (verdict, _) = pass.run(false, false, Some(path), None);
        assert_eq!(verdict, Verdict::Refused);
        assert!(shared_root(&global, path, "shared").is_err());
        assert_eq!(SHAREDFF_GIT_CALLS.with(std::cell::Cell::get), before);
        fs::remove_dir_all(global).unwrap();
    }

    #[test]
    fn checkout_provenance_rejects_a_linked_git_directory_before_git() {
        let global = temp_dir("git-link");
        let repo = global.join("registered");
        fs::create_dir(&repo).unwrap();
        let git = global.join("elsewhere");
        fs::create_dir(&git).unwrap();
        symlink(git, repo.join(".git")).unwrap();
        let registry = serde_json::json!({"projects": {"example": {"path": repo}}});
        fs::write(global.join("registry.json"), registry.to_string()).unwrap();
        let path = repo.to_str().unwrap();
        let pass = SharedFfPass::new(global.clone(), None);
        let before = SHAREDFF_GIT_CALLS.with(std::cell::Cell::get);
        let (verdict, reason) = pass.run(false, false, Some(path), None);
        assert_eq!(verdict, Verdict::Refused);
        assert!(reason.contains(".git"), "{reason}");
        assert!(shared_root(&global, path, "shared").is_err());
        assert_eq!(SHAREDFF_GIT_CALLS.with(std::cell::Cell::get), before);
        fs::remove_dir_all(global).unwrap();
    }

    #[test]
    fn hardening_rejects_git_remote_helper_and_refspec_branch_tokens() {
        assert!(!valid_git_token("fd::1"), "fd:: remote helper must be rejected");
        assert!(!valid_git_token("evil::payload"), "arbitrary helper:: must be rejected");
        assert!(valid_git_token("https://[::1]/repo.git"), "IPv6 URL must remain valid");
        let (verdict, msg) = run_pass(
            Some("/nonexistent-hardening-path"),
            "origin",
            "+main:refs/heads/pwn",
            5,
            false,
            false,
            None,
            true,
        );
        assert_eq!(verdict, Verdict::Refused);
        assert!(
            msg.contains("invalid remote or branch name"),
            "refspec branch must be rejected before touching filesystem: {msg}"
        );
    }

    #[test]
    fn hardening_do_restore_fails_closed_on_broken_symlink() {
        let dir = temp_dir("broken-link");
        let broken = dir.join("checkout-link");
        symlink(dir.join("missing-target"), &broken).unwrap();
        let broken_s = broken.to_str().unwrap();
        let err = do_restore(broken_s, broken_s, "main", "main", false, &|| {
            Some("grant-reached".into())
        })
        .unwrap_err();
        let _ = fs::remove_dir_all(&dir);
        assert_ne!(
            err, "grant-reached",
            "do_restore must fail closed when canonicalize fails instead of falling back to raw path"
        );
    }

    #[test]
    fn hardening_in_flight_detects_dangling_symlink_lock() {
        let dir = temp_dir("dangling-lock");
        symlink(dir.join("missing-lock-target"), dir.join("index.lock")).unwrap();
        let found = in_flight(dir.to_str().unwrap(), false);
        let _ = fs::remove_dir_all(&dir);
        assert!(
            found.contains(&"index.lock"),
            "dangling index.lock symlink must still be detected as in-flight: {found:?}"
        );
    }

    #[test]
    fn hardening_parse_status_paths_handles_non_utf8_without_panic() {
        let got = parse_status_paths(b"M\xffx\0 M ok.rs\0");
        assert_eq!(got, vec!["ok.rs"]);
    }

    #[test]
    fn part13q_sharedff_identity_and_symbolic_ref_spawn_zero_git() {
        let dir = temp_dir("part13q-nospawn");
        let repo = dir.join("main-repo");
        fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["commit", "--allow-empty", "-q", "-m", "c1"]);
        let wt = dir.join("linked-wt");
        run(&["worktree", "add", "-q", "-b", "lane/x", wt.to_str().unwrap()]);

        let g0 = SHAREDFF_GIT_CALLS.with(std::cell::Cell::get);
        let gd = identity(repo.to_str().unwrap()).expect("main repo identity");
        assert!(gd.ends_with("/.git"), "expected .git path, got {gd}");
        let (rc, branch) = head_symbolic_short(repo.to_str().unwrap());
        assert_eq!((rc, branch.as_str()), (0, "main"));
        let wt_err = identity(wt.to_str().unwrap()).unwrap_err();
        assert!(wt_err.contains("linked worktree"), "expected linked worktree refusal, got {wt_err}");
        let (wrc, wbranch) = head_symbolic_short(wt.to_str().unwrap());
        assert_eq!((wrc, wbranch.as_str()), (0, "lane/x"));
        let g1 = SHAREDFF_GIT_CALLS.with(std::cell::Cell::get);
        assert_eq!(g1 - g0, 0, "identity + head_symbolic_short must spawn 0 git processes");
        let _ = fs::remove_dir_all(&dir);
    }
}
