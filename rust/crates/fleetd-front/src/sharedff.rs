
use fleetd_infra::child::{capped, QUIET_GIT};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_no_follow, shared_target, LockGuard};
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::settings::timed;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RESTORE_KEY: &str = "shared_checkout.restore_seat";
const PRESERVE_REF_PREFIX: &str = "refs/preserve/shared-ff-restore-";
const LOCK_NAME: &str = "fleet-shared-ff.lock";
const RECORD_NAME: &str = "fleet-shared-ff.UNKNOWN.json";
const IN_FLIGHT: &[&str] = &["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge", "rebase-apply", "index.lock", "BISECT_LOG"];
const SCRUB: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_COMMON_DIR", "GIT_PREFIX"];
const GIT_OUTPUT_MAX: usize = 4 * 1024 * 1024;
const FILE_READ_MAX: u64 = 4 * 1024 * 1024;
const LOCAL_TIMEOUT_S: u64 = 60;
const USAGE: &str = "usage: fleet shared-ff [--apply [--restore]] [--repo PATH]\n\
Fast-forwards the shared checkout to <shared_ff.remote>/<shared_ff.branch> when it is on that branch with no tracked \
change, as fleetd's own timer does every shared_ff.interval_s. Bare, it fetches and says what --apply would do. \
--restore, from the seat shared_checkout.restore_seat names while its --until stands, first preserves the tracked changes under \
refs/preserve/ and resets the tracked tree to HEAD; with --repo, only a shared checkout the registry holds. Exit 0 current, fast-forwarded or would; 1 refused; 3 UNKNOWN; 2 usage.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict { Current, Behind, Moved, Refused, Unknown }

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Behind => "behind",
            Self::Moved => "fast-forwarded",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
    fn exit_code(self) -> i32 {
        match self { Self::Current | Self::Behind | Self::Moved => 0, Self::Refused => 1, Self::Unknown => 3 }
    }
}

struct SharedFfSettings {
    checkout: String,
    remote: String,
    branch: String,
    fetch_timeout_s: u64,
    interval_s: i64,
    first_s: u64,
    follow_detached: bool,
    rail_profile: String,
}

impl Default for SharedFfSettings {
    fn default() -> Self {
        Self { checkout: String::new(), remote: "origin".into(), branch: "main".into(), fetch_timeout_s: 60, interval_s: 300, first_s: 300, follow_detached: true, rail_profile: "rail,leak".into() }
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
    if let Some(s) = m.get("shared_ff.remote").and_then(Value::as_str).filter(|s| !s.is_empty()) { out.remote = s.to_owned(); }
    if let Some(s) = m.get("shared_ff.branch").and_then(Value::as_str).filter(|s| !s.is_empty()) { out.branch = s.to_owned(); }
    if let Some(n) = m.get("shared_ff.fetch_timeout_s").and_then(Value::as_i64).filter(|&n| n > 0) { out.fetch_timeout_s = (n as u64).min(600); }
    if let Some(n) = m.get("shared_ff.interval_s").and_then(Value::as_i64) { out.interval_s = n.clamp(0, 86_400); }
    if let Some(n) = m.get("shared_ff.first_s").and_then(Value::as_i64).filter(|&n| n > 0) { out.first_s = (n as u64).min(86_400); }
    if let Some(b) = m.get("shared_ff.follow_detached").and_then(Value::as_bool) { out.follow_detached = b; }
    if let Some(s) = m.get("judge.rail_profile").and_then(Value::as_str) { out.rail_profile = s.to_owned(); }
    out
}

fn now_epoch_f64() -> f64 {
    UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or_else(|| {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
    })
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

fn is_git_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn has_remote_helper_prefix(s: &str) -> bool {
    s.find("::")
        .is_some_and(|i| !s[..i].contains('/') && !s[..i].contains('['))
}

fn valid_git_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains("..")
        && !has_remote_helper_prefix(s)
        && !s.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
}

fn valid_branch_name(s: &str) -> bool {
    valid_git_token(s)
        && !s.starts_with(['/', '+', '.'])
        && !s.ends_with(['/', '.'])
        && !s.ends_with(".lock")
        && !s.contains("//")
        && !s.contains("/.")
        && !s.contains("@{")
        && !s.contains([':', '~', '^', '?', '*', '[', '\\'])
}

#[cfg(test)]
thread_local! {
    static SHAREDFF_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn run_git_raw(root: &str, args: &[&str], timeout_s: u64) -> Result<GitRes, String> {
    #[cfg(test)]
    SHAREDFF_GIT_CALLS.with(|c| c.set(c.get() + 1));
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never"])
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in SCRUB { cmd.env_remove(key); }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG").env_remove("GIT_CONFIG_COUNT").env_remove("GIT_CONFIG_PARAMETERS");
    // Only the two network operations may need the user's configured transport helper.
    if !matches!(args.first().copied(), Some("ls-remote" | "fetch")) {
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
    let got = capped(&mut cmd, None, Duration::from_secs(timeout_s.max(1)), GIT_OUTPUT_MAX).map_err(|e| e.to_string())?;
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
    if !valid_git_token(remote) || !valid_branch_name(branch) {
        return Err(format!("invalid remote or branch name ({remote}/{branch})"));
    }
    let (rc, said) = git(root, &["ls-remote", "--", remote, &format!("refs/heads/{branch}")], Some(timeout_s));
    let target = if rc == 0 { said.split_whitespace().next().unwrap_or("").to_owned() } else { String::new() };
    if rc != 0 || !is_git_oid(&target) {
        return Err(format!("{remote}/{branch} is unreadable: {}", if rc != 0 { first_line(&said) } else { "no such branch" }));
    }
    let (rc, out) = git(root, &["fetch", "-q", "--", remote, branch], Some(timeout_s));
    if rc != 0 { return Err(format!("git fetch {remote} {branch} refused: {}", first_line(&out))); }
    Ok(target)
}

/// Prove custody from the selected remote's advertised branch tips, never a stale tracking ref alone.
fn on_remote(root: &str, remote: &str, at: &str, target: &str, timeout_s: u64) -> bool {
    if git(root, &["merge-base", "--is-ancestor", at, target], None).0 == 0 { return true; }
    let Ok(res) = run_git_raw(root, &["ls-remote", "--heads", "--", remote], timeout_s) else { return false };
    if res.rc != 0 || res.timed_out || res.truncated { return false; }
    let heads = String::from_utf8_lossy(&res.stdout);
    let live: HashSet<&str> = heads.lines().filter_map(|l| l.split_once('\t')).filter_map(|(o, n)| n.starts_with("refs/heads/").then_some(o)).collect();
    if live.contains(at) { return true; }
    let (rc, held) = git(root, &["for-each-ref", "--format=%(objectname)", "--contains", at, &format!("refs/remotes/{remote}/")], None);
    rc == 0 && held.lines().any(|oid| live.contains(oid))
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
    let (rc, now) = git(root, &["rev-parse", "HEAD"], None);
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
    let (rc, at) = git(root, &["rev-parse", "HEAD"], None);
    let at = at.trim().to_owned();
    if rc != 0 || !on_remote(root, remote, &at, &target, timeout_s) {
        return (Verdict::Refused, format!("left on {stray}: its {} is neither an ancestor of {remote}/{branch} {} nor on any branch of {remote}, so it holds work the trunk lacks", short_sha(&at), short_sha(&target)));
    }
    let full_ref = format!("refs/heads/{branch}");
    let (rc, old_raw) = git(root, &["rev-parse", "--verify", "-q", &full_ref], None);
    let old = if rc == 0 { old_raw.trim().to_owned() } else { String::new() };
    if !old.is_empty() && git(root, &["merge-base", "--is-ancestor", &old, &target], None).0 != 0 {
        return (Verdict::Refused, format!("left on {stray}: local {branch} {} is not an ancestor of {remote}/{branch} {}, so moving it would drop its commits", short_sha(&old), short_sha(&target)));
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

fn fast_forward(root: &str, branch: &str, head: &str, gitdir: &str, follow_detached: bool) -> (Verdict, String) {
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
    let (rc, at) = git(root, &["rev-parse", "HEAD"], None);
    let at = at.trim().to_owned();
    if rc != 0 || !is_git_oid(&at) {
        return (Verdict::Refused, format!("left: {root} HEAD is unreadable: {}", first_line(&at)));
    }
    if at == head { return (Verdict::Current, format!("already at {}", short_sha(head))); }
    if git(root, &["merge-base", "--is-ancestor", &at, head], None).0 != 0 {
        return (Verdict::Refused, format!("left: {root}'s {} is not an ancestor of {}", short_sha(&at), short_sha(head)));
    }
    if over > 0 {
        let (rc, out) = git(root, &["add", "-u"], None);
        if rc != 0 { return (Verdict::Refused, format!("left: git add -u refused in {root}: {}", first_line(&out))); }
    }
    let (name, args): (&str, &[&str]) = if detached { ("checkout --detach", &["checkout", "-q", "--detach", head]) } else { ("merge --ff-only", &["merge", "-q", "--ff-only", head]) };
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

fn do_restore(root: &str, gitdir: &str, branch: &str, cur: &str, detached: bool, grant: &dyn Fn() -> Option<String>) -> Result<String, String> {
    let Some(real) = realpath_checked(root) else {
        return Err(format!("{root} cannot be resolved to a physical path"));
    };
    if real != root { return Err(format!("{root} is not the checkout's physical path ({real})")); }
    if detached || cur.trim() != branch {
        return Err(format!("{root} is not on {branch} by name ({})", if cur.trim().is_empty() { "detached HEAD" } else { cur.trim() }));
    }
    let held = in_flight(gitdir, true);
    if !held.is_empty() { return Err(format!("a git operation is in flight in {root} ({})", held.join(", "))); }
    if let Some(why) = grant() { return Err(why); }
    let (rc, kept) = git(root, &["stash", "create", "shared-ff restore: tracked changes before reset --hard HEAD"], None);
    if rc != 0 { return Err(format!("git stash create refused in {root}: {}", first_line(&kept))); }
    let kept = kept.trim();
    let note = if !kept.is_empty() {
        let pref = format!("{PRESERVE_REF_PREFIX}{}", now_epoch_f64() as u64);
        let (rc, out) = git(root, &["update-ref", &pref, kept], None);
        if rc != 0 { return Err(format!("the tracked changes could not be preserved at {pref}: {}", first_line(&out))); }
        format!("tracked changes preserved at {pref} {}", short_sha(kept))
    } else { "no tracked change to preserve".into() };
    if let Some(why) = grant() { return Err(format!("{why}; the tree was not reset ({note})")); }
    let (rc, out) = git(root, &["reset", "-q", "--hard", "HEAD"], None);
    if rc != 0 { return Err(format!("git reset --hard HEAD refused in {root} ({note}): {}", first_line(&out))); }
    Ok(format!("restored {root}'s tracked tree to HEAD ({note})"))
}

fn declared(root: &str, remote: String, branch: String) -> (String, String) {
    let (rc_r, dr) = git(root, &["config", "--local", "--get", "fab.trunkRemote"], None);
    let (rc_b, db) = git(root, &["config", "--local", "--get", "fab.trunkRef"], None);
    if rc_r == 0 && rc_b == 0 {
        let (r, b) = (dr.trim(), db.trim().strip_prefix("refs/heads/").unwrap_or(db.trim()));
        if !r.is_empty() && !b.is_empty() { return (r.to_owned(), b.to_owned()); }
    }
    (remote, branch)
}

fn registered_checkout(global: &Path, path: &str) -> bool {
    let Ok((bytes, _)) = shared_target(&global.join("registry.json")).and_then(|p| read_no_follow(&p, FILE_READ_MAX, false)) else { return false };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return false };
    doc.get("projects").and_then(Value::as_object).is_some_and(|projects| {
        projects.values().filter_map(|p| p.get("path").and_then(Value::as_str))
            .any(|p| !p.is_empty() && realpath_checked(&expand_abs_path(p)).as_deref() == Some(path))
    })
}

// Verify provenance before even reading repository-local Git configuration. Explicit
// restore still requires registration, not just the default checkout setting.
fn trusted_checkout(global: &Path, repo: &str, configured: Option<&str>) -> Result<String, String> {
    use std::os::unix::fs::MetadataExt;
    let expanded = expand_abs_path(repo);
    let path = realpath_checked(&expanded)
        .ok_or_else(|| format!("{expanded} is not a shared checkout: path cannot be resolved"))?;
    if configured.and_then(realpath_checked).as_deref() != Some(&path) && !registered_checkout(global, &path) {
        return Err(format!("{path} is not a shared checkout the registry holds"));
    }
    let root = fs::metadata(&path).map_err(|e| format!("{path} is unreadable: {e}"))?;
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
    let (rc, profile) = git(&path, &["config", "--local", "--get", "fab.guard.profile"], None);
    let allowed: HashSet<&str> = rail_profile.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if has_lane && rc == 0 && allowed.contains(profile.trim()) {
        Ok(path)
    } else {
        Err(format!("{path} is not a shared checkout the registry holds"))
    }
}

fn run_pass(root: Option<&str>, remote: &str, branch: &str, timeout_s: u64, apply: bool, follow_detached: bool, restore: Option<&dyn Fn() -> Option<String>>) -> (Verdict, String) {
    if !valid_git_token(remote) || !valid_branch_name(branch) {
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
    if (rc != 0 || cur.trim() != branch) && !(detached && follow_detached) {
        if rc == 0 && !cur.trim().is_empty() {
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
        if rc != 0 || !is_git_oid(at) {
            return (Verdict::Refused, format!("{restored}{root} HEAD is unreadable: {}", first_line(at)));
        }
        if at == target { return (Verdict::Current, format!("{restored}{root} is at {remote}/{branch} {}", short_sha(&target))); }
        let is_anc = fleetd_infra::revlist_cache::is_ancestor(Path::new(root), at, &target, || {
            match git(root, &["merge-base", "--is-ancestor", at, &target], None).0 {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(()),
            }
        });
        if is_anc != Ok(true) {
            return (Verdict::Refused, format!("{restored}{root}'s {} is not an ancestor of {remote}/{branch} {}", short_sha(at), short_sha(&target)));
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
    let (v, line) = fast_forward(root, branch, &target, &gitdir, follow_detached);
    (v, format!("{restored}{line}"))
}

pub(crate) struct SharedFfPass { global: PathBuf, release_root: Option<PathBuf>, lock: Mutex<()> }

impl SharedFfPass {
    pub(crate) fn new(global: PathBuf, release_root: Option<PathBuf>) -> Self {
        Self { global, release_root, lock: Mutex::new(()) }
    }

    pub(crate) fn run(&self, apply: bool, repo: Option<&str>, restore: Option<&dyn Fn() -> Option<String>>) -> (Verdict, String) {
        let _held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let s = load_settings(&self.global);
        let configured = resolve_checkout(&s, self.release_root.as_deref());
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
        run_pass(root.as_deref(), &remote, &branch, s.fetch_timeout_s, apply, s.follow_detached, restore)
    }

    pub(crate) fn answer(&self, args: &[String], caller: Option<&str>) -> CliAnswer {
        let (mut apply, mut restore, mut repo, mut i) = (false, false, None::<String>, 0);
        while i < args.len() {
            match args[i].as_str() {
                "-h" | "--help" => return CliAnswer::out(0, vec![USAGE.to_owned()]),
                "--apply" => apply = true,
                "--restore" => restore = true,
                "--repo" if i + 1 < args.len() => { i += 1; repo = Some(args[i].clone()); }
                w if w.starts_with("--repo=") => repo = Some(w["--repo=".len()..].to_owned()),
                other => return CliAnswer { lines: Vec::new(), notes: vec![format!("fleet shared-ff: {} is not taken here", crate::settings::py_str(other)), USAGE.to_owned()], rc: 2 },
            }
            i += 1;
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
        let (verdict, line) = self.run(apply, repo.as_deref(), grant);
        CliAnswer::out(verdict.exit_code(), vec![format!("shared-ff {}: {line}", verdict.as_str())])
    }
}

pub(crate) const PASS: &str = "timer:pass:shared-ff";
pub(crate) const PASS_DOC: &str = "fast-forward the shared checkout every shared_ff.interval_s";
const FLOOR_S: u64 = 60;

/// The first pass's delay after start (`shared_ff.first_s`).
pub(crate) fn first(global: &Path) -> Duration {
    Duration::from_secs(load_settings(global).first_s)
}

pub(crate) struct Tick {
    global: PathBuf,
    pass: SharedFfPass,
}

impl Tick {
    pub(crate) fn new(global: &Path, release_root: Option<PathBuf>) -> Tick {
        Tick { global: global.to_path_buf(), pass: SharedFfPass::new(global.to_path_buf(), release_root) }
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
        match self.pass.run(true, None, None) {
            (Verdict::Moved, _) => Outcome::Changed,
            (Verdict::Refused | Verdict::Unknown, line) => Outcome::Failed(line),
            _ => Outcome::Unchanged,
        }
    }
}

#[cfg(test)]
mod security_audit7_tests {
    use super::*;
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
    use std::os::unix::fs::symlink;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hardening-sharedff-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn checkout_provenance_precedes_git_for_an_explicit_repo_and_restore() {
        let global = temp_dir("provenance");
        let repo = global.join("unregistered");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let path = repo.to_str().unwrap();
        let pass = SharedFfPass::new(global.clone(), None);
        let before = SHAREDFF_GIT_CALLS.with(std::cell::Cell::get);
        let (verdict, _) = pass.run(false, Some(path), None);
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
        let (verdict, reason) = pass.run(false, Some(path), None);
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
