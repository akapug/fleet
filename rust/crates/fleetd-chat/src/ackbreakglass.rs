//! `fleet chat ack --break-glass`: ack with `origin/main`'s ack door when the live release's own
//! ack door is what is broken (gen3 `fleetd/chatread/ackbreakglass.py` + `fleetd/breakglass.py`).
//!
//! Only the configured integrator (`seats.integrator_seat`) or an owner (`chat.owner_names`),
//! proved by an authenticated principal identity, is admitted. Materialization refuses any
//! `origin/main` commit that does not descend from the live release commit, writes a durable
//! `intent` row to `<state_dir>/ack-breakglass.jsonl` BEFORE running main's door, always releases
//! the temporary worktree, and appends an `outcome` row after.

use crate::ackop::Acker;
use crate::settings::Settings;
use crate::store::ChatStore;
use fleetd_infra::crypto;
use fleetd_infra::fs::{open_no_follow, read_regular};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const ENTRY: &str = "fleetd.chatread.ackbreakglass";
pub const LEDGER: &str = "ack-breakglass.jsonl";
pub const FLAG: &str = "--break-glass";
pub const VERB: &str = "fleet chat ack --break-glass";
pub const TIMEOUT_S: u64 = 120;
pub const REF: &str = "origin/main";
/// The temp parent each break-glass tree sits in is named this plus a random tag (`<tmp>/breakglass-<tag>/<sha12>`); work
/// gc reads it to leave these rooms to their owner (fleetd_tasks::retire::lifecycles).
pub const TREE_PARENT_PREFIX: &str = "breakglass-";

/// Authenticated caller context proved on the fleetd socket.
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub name: String,
    pub principal_id: Option<String>,
}

/// Output of materializing `origin/main` into a temporary detached worktree.
#[derive(Debug, Clone)]
pub struct Materialized {
    pub tree: PathBuf,
    pub sha: String,
    pub fetch_note: Option<String>,
}

/// Result returned by running `origin/main`'s ack entry.
#[derive(Debug, Clone)]
pub struct EntryOutcome {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i64,
    pub why: Option<String>,
}

/// Pluggable hooks for break-glass materialization, release, and entry execution (real git +
/// subprocess defaults provided by [`DefaultHooks`]).
pub trait BreakGlassHooks {
    fn repo(&self, settings: &Settings) -> Option<PathBuf>;
    fn live_commit(&self) -> Option<String>;
    fn state_dir(&self) -> PathBuf;
    fn materialize(&self, repo: &Path, live: Option<&str>) -> std::result::Result<Materialized, String>;
    fn release(&self, repo: &Path, tree: &Path);
    fn run_entry(&self, tree: &Path, module: &str, job: &Value, timeout_s: u64) -> EntryOutcome;
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn err_outcome(why: impl Into<String>) -> EntryOutcome {
    EntryOutcome { lines: Vec::new(), notes: Vec::new(), rc: 1, why: Some(why.into()) }
}

/// `breakglass.admit`: `None` when `ctx` carries a proved identity matching `integrator` or one of
/// `owners`; otherwise the refusal reason.
pub fn admit(ctx: &CallerContext, integrator: &str, owners: &[String], what: &str) -> Option<String> {
    let name = ctx.name.trim();
    if name.is_empty() || ctx.principal_id.as_deref().is_none_or(|p| p.trim().is_empty()) {
        let who = if name.is_empty() { "an unnamed caller" } else { name };
        return Some(format!("{who} carries no proved identity; {what}"));
    }
    let integ = integrator.trim();
    if (!integ.is_empty() && name == integ) || owners.iter().any(|o| o.eq_ignore_ascii_case(name)) {
        return None;
    }
    let shown = if integ.is_empty() { "unset" } else { integ };
    Some(format!("{name} is neither the integrator (seats.integrator_seat: {shown}) nor the owner; {what}"))
}

/// Append one durable JSONL row to `<state_dir>/<ledger>` (`breakglass.record`).
pub fn record_ledger(state_dir: &Path, ledger: &str, row: &Value) -> Option<PathBuf> {
    let path = state_dir.join(ledger);
    if fs::create_dir_all(state_dir).is_err() { return None; }
    let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));
    let mut line = serde_json::to_vec(row).ok()?;
    line.push(b'\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    let mut file = match open_no_follow(&path, &mut opts, false) {
        Ok(f) => f,
        Err(_) => return None,
    };
    if file.write_all(&line).is_err() || file.sync_data().is_err() { return None; }
    Some(path)
}

fn record_phase(
    state_dir: &Path,
    head: &Map<String, Value>,
    phase: &str,
    extra: impl IntoIterator<Item = (&'static str, Value)>,
) -> Option<PathBuf> {
    let mut row = head.clone();
    row.insert("phase".into(), json!(phase));
    row.insert("at".into(), json!(now_secs()));
    for (k, v) in extra {
        row.insert(k.into(), v);
    }
    record_ledger(state_dir, LEDGER, &Value::Object(row))
}

/// `breakglass.live_commit`: read the commit of the release `front` (else `current`) selects in
/// `estate` (`<global>/artifacts/fleet`).
pub fn read_live_commit(estate: &Path) -> Option<String> {
    let releases = fs::canonicalize(estate.join("releases")).ok()?;
    for link in ["front", "current"] {
        let Ok(resolved) = fs::canonicalize(estate.join(link)) else { continue };
        if resolved.parent() != Some(releases.as_path()) || !resolved.is_dir() { continue; }
        let commit = match read_regular(&resolved.join("artifact-manifest.json")) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok()
                .and_then(|v| v.get("commit").and_then(Value::as_str).map(str::to_string)),
            Err(_) => None,
        };
        if let Some(c) = commit.filter(|c| is_sha40(c)) {
            return Some(c);
        }
        if let Some(base) = resolved.file_name().map(|n| n.to_string_lossy().to_string()) {
            return Some(base);
        }
    }
    None
}

const GIT_SELECT_ENV: [&str; 5] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"];

fn resolve_git_dir(repo: &Path) -> Option<PathBuf> {
    let dot = repo.join(".git");
    if let Ok(md) = fs::metadata(&dot) {
        if md.is_dir() { return Some(dot); }
        if md.is_file() {
            let bytes = match read_regular(&dot) { Ok(b) => b, Err(_) => return None };
            let target = std::str::from_utf8(&bytes).ok()?.lines().next()?.strip_prefix("gitdir:")?.trim();
            if target.is_empty() { return None; }
            let p = Path::new(target);
            let resolved = if p.is_absolute() { p.to_path_buf() } else { repo.join(p) };
            return resolved.is_dir().then_some(resolved);
        }
    }
    (repo.join("HEAD").is_file() && repo.join("objects").is_dir()).then(|| repo.to_path_buf())
}

fn run_git_cmd(mut cmd: Command, drop_global_cfg: bool, timeout: Duration) -> std::io::Result<fleetd_infra::child::Bounded> {
    for k in GIT_SELECT_ENV { cmd.env_remove(k); }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if drop_global_cfg {
        if std::env::var_os("GIT_CONFIG_GLOBAL").is_some_and(|v| v == "/dev/null") { cmd.env_remove("GIT_CONFIG_GLOBAL"); }
    } else {
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
    let got = fleetd_infra::child::capped(&mut cmd, None, timeout, 4 << 20)?;
    if !got.finished() { return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "git timed out")); }
    Ok(got)
}

fn run_git_dir(git_dir: &Path, args: &[&str], drop_global_cfg: bool) -> std::io::Result<fleetd_infra::child::Bounded> {
    let secs = if args.first() == Some(&"fetch") { 60 } else { 15 };
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(git_dir).args(args);
    run_git_cmd(cmd, drop_global_cfg, Duration::from_secs(secs))
}

/// `breakglass.materialize`: fetch `origin main` (falling back to last fetched ref with a note),
/// verify `sha` descends from `live`, and attach a temporary detached worktree.
pub fn materialize_git(repo: &Path, live: Option<&str>, git_ref: &str) -> std::result::Result<Materialized, String> {
    let git_dir = resolve_git_dir(repo).ok_or_else(|| format!("{} is not a git repository", repo.display()))?;
    let fetch_note = match run_git_dir(&git_dir, &["fetch", "--quiet", "origin", "main"], true) {
        Ok(out) if out.ok() => None,
        Ok(out) => {
            let err = out.err_text();
            let last = err.trim().lines().last().unwrap_or("no stderr");
            let clip: String = last.chars().take(200).collect();
            Some(format!("the fetch of origin main exited {} ({clip}); used the last fetched {git_ref}", out.code().unwrap_or(-1)))
        }
        Err(e) => Some(format!("the fetch of origin main did not run: {e}; used the last fetched {git_ref}")),
    };
    let rev = format!("{git_ref}^{{commit}}");
    let got = run_git_dir(&git_dir, &["rev-parse", "--verify", "-q", &rev], false).map_err(|e| format!("git rev-parse failed: {e}"))?;
    let sha = got.out_text().trim().to_string();
    if !got.ok() || !is_sha40(&sha) {
        return Err(format!("{git_ref} names no commit in {}", repo.display()));
    }
    let Some(live_sha) = live.filter(|s| !s.is_empty()) else {
        return Err(format!("the live release's commit could not be read, so nothing shows {git_ref} {} is not older than live", &sha[..12]));
    };
    if sha != live_sha {
        let anc = run_git_dir(&git_dir, &["merge-base", "--is-ancestor", live_sha, &sha], false).map_err(|e| format!("git merge-base failed: {e}"))?;
        if !anc.ok() {
            let suffix = if fetch_note.is_some() { " (as last fetched)" } else { "" };
            return Err(format!("{git_ref} {}{suffix} does not descend from the live release's commit {}; break glass never runs code older than live", &sha[..12], live_sha.chars().take(12).collect::<String>()));
        }
    }
    let tag = crypto::hex_encode(&crypto::random_bytes::<6>().unwrap_or([0u8; 6]));
    let parent = std::env::temp_dir().join(format!("{TREE_PARENT_PREFIX}{tag}"));
    fs::create_dir_all(&parent).map_err(|e| format!("mkdtemp failed: {e}"))?;
    let tree = parent.join(&sha[..12]);
    let tree_s = tree.to_string_lossy().to_string();
    let add = run_git_dir(&git_dir, &["worktree", "add", "--detach", "--quiet", &tree_s, &sha], false).map_err(|e| {
        let _ = fs::remove_dir_all(&parent);
        format!("git worktree add failed: {e}")
    })?;
    if !add.ok() {
        let _ = fs::remove_dir_all(&parent);
        let stderr = add.err_text();
        let tail: String = stderr.trim().chars().rev().take(300).collect::<String>().chars().rev().collect();
        return Err(format!("git worktree add of {} exited {}: {tail}", &sha[..12], add.code().unwrap_or(-1)));
    }
    Ok(Materialized { tree, sha, fetch_note })
}

/// `breakglass.release`: remove the temporary detached worktree and its temp parent folder.
pub fn release_git(repo: &Path, tree: &Path) {
    let tree_s = tree.to_string_lossy().to_string();
    if let Some(git_dir) = resolve_git_dir(repo) { let _ = run_git_dir(&git_dir, &["worktree", "remove", "--force", &tree_s], false); }
    if let Some(parent) = tree.parent() { let _ = fs::remove_dir_all(parent); }
}

fn run_acker(job: &Map<String, Value>) -> (Vec<String>, Vec<String>, i64) {
    let dir = |k: &str| job.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from);
    let chat_dir = PathBuf::from(job.get("chat_dir").and_then(Value::as_str).unwrap_or(""));
    let global_dir = dir("global_dir").unwrap_or_else(|| chat_dir.parent().unwrap_or(Path::new(".")).to_path_buf());
    // A job that names no settings root (gen3's shape) reads the estate's, not the front's state root it names as global_dir.
    let settings_root = dir("settings_root").unwrap_or_else(|| fleetd_infra::fs::effective_settings_root(&global_dir).to_path_buf());
    let store = ChatStore::new(&chat_dir, &global_dir).with_settings_root(&settings_root);
    let settings = Settings::new(&settings_root);
    let args: Vec<String> = job.get("args").and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let seat = job.get("seat").and_then(Value::as_str).unwrap_or("");
    let (note, session) = (job.get("note").and_then(Value::as_str), job.get("session").and_then(Value::as_str));
    (Acker { store: &store, settings: &settings }).render(&args, seat, note, session)
}

/// `ackbreakglass.entry`: main's side of the stdin/stdout contract.
/// `job`: `{args, note, seat, session, chat_dir, global_dir?}` -> `{lines, notes, rc}`.
pub fn entry(job: &Map<String, Value>) -> Value {
    let (lines, notes, rc) = run_acker(job);
    json!({"lines": lines, "notes": notes, "rc": rc})
}

/// Default production hooks reading settings and running real git / entry.
pub struct DefaultHooks<'a> {
    pub store: &'a ChatStore,
}

impl BreakGlassHooks for DefaultHooks<'_> {
    fn repo(&self, settings: &Settings) -> Option<PathBuf> {
        settings.foreign("shared_ff.checkout").and_then(|v| v.as_str().map(PathBuf::from))
    }

    fn live_commit(&self) -> Option<String> {
        read_live_commit(&self.store.fleet_global().join("artifacts").join("fleet"))
    }

    /// gen3 `<fleet global>/.state` (ackbreakglass.py:11).
    fn state_dir(&self) -> PathBuf { self.store.fleet_global().join(".state") }

    fn materialize(&self, repo: &Path, live: Option<&str>) -> std::result::Result<Materialized, String> {
        materialize_git(repo, live, REF)
    }

    fn release(&self, repo: &Path, tree: &Path) { release_git(repo, tree); }

    fn run_entry(&self, _tree: &Path, _module: &str, job: &Value, _timeout_s: u64) -> EntryOutcome {
        let Some(obj) = job.as_object() else { return err_outcome("break-glass job must be an object"); };
        let (lines, notes, rc) = run_acker(obj);
        EntryOutcome { lines, notes, rc, why: None }
    }
}

/// `ackbreakglass.serve`: handle `chat.ack` with `--break-glass` stripped out of `args`.
/// Returns `(lines, notes, rc)` matching `ack.render_ack`.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    store: &ChatStore,
    settings: &Settings,
    ctx: &CallerContext,
    args: &[String],
    note: Option<&str>,
    session: Option<&str>,
    hooks: &dyn BreakGlassHooks,
) -> (Vec<String>, Vec<String>, i64) {
    let integrator = settings.foreign("seats.integrator_seat")
        .and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    let owners = settings.words("chat.owner_names");
    if let Some(denied) = admit(ctx, &integrator, &owners, "break glass acks with origin/main's unreleased code") {
        return (Vec::new(), vec![format!("{VERB}: refused - {denied}; nothing was acked")], 1);
    }
    let Some(repo) = hooks.repo(settings).filter(|p| p.is_dir()) else {
        return (Vec::new(), vec![format!("{VERB}: no shared checkout to read origin/main from (shared_ff.checkout); nothing was acked")], 1);
    };
    let state_dir = hooks.state_dir();
    let head = json!({"v": 1, "verb": VERB, "actor": ctx.name, "args": args, "session": session})
        .as_object().cloned().unwrap_or_default();
    let live = hooks.live_commit();
    let (mut sha, mut fetch_note, mut ledger) = (None, None, None);
    let outcome = match hooks.materialize(&repo, live.as_deref()) {
        Err(exc) => err_outcome(format!("origin/main was not materialized: {exc}")),
        Ok(mat) => {
            sha = Some(mat.sha.clone());
            fetch_note = mat.fetch_note.clone();
            ledger = record_phase(&state_dir, &head, "intent", [
                ("main_sha", json!(mat.sha)),
                ("fetch_note", json!(mat.fetch_note)),
            ]);
            let res = if ledger.is_some() {
                let job = json!({
                    "args": args, "note": note, "seat": ctx.name, "session": session,
                    "chat_dir": store.chat_dir.to_string_lossy(),
                    "global_dir": store.global_dir.to_string_lossy(),
                    "settings_root": store.settings_root().to_string_lossy(),
                });
                hooks.run_entry(&mat.tree, ENTRY, &job, TIMEOUT_S)
            } else {
                err_outcome(format!("the intent row was not recorded in {}, so main's ack door was not run", state_dir.display()))
            };
            hooks.release(&repo, &mat.tree);
            res
        }
    };
    let rc = if outcome.why.is_none() { outcome.rc } else { 1 };
    if ledger.is_some() {
        let _ = record_phase(&state_dir, &head, "outcome", [
            ("main_sha", json!(sha)),
            ("rc", json!(rc)),
            ("why", json!(outcome.why)),
        ]);
    }
    let sha12 = sha.as_deref().map(|s| s.chars().take(12).collect::<String>()).unwrap_or_else(|| "?".into());
    let led_str = ledger.as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "NOT recorded".into());
    let extra_note = fetch_note.as_deref().map(|n| format!("; {n}")).unwrap_or_default();
    let said = format!("{VERB}: with origin/main {sha12}'s ack door, not the live release's; intent row {led_str}{extra_note}");
    if let Some(why) = outcome.why {
        return (Vec::new(), vec![said, format!("{VERB}: nothing was acked: {why}")], 1);
    }
    let mut notes = vec![said];
    notes.extend(outcome.notes);
    (outcome.lines, notes, rc)
}

#[cfg(test)]
mod timeout_tests {
    use super::*;

    fn run_git_with_timeout(repo: &Path, args: &[&str], drop_global_cfg: bool, timeout: Duration) -> std::io::Result<fleetd_infra::child::Bounded> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(repo).args(args);
        run_git_cmd(cmd, drop_global_cfg, timeout)
    }

    #[test]
    fn run_git_with_timeout_bounds_stalling_child() {
        let tmp = std::env::temp_dir().join(format!("fleetd-ackbg-timeout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Use a real git alias via -c to stall without mutating process-wide PATH.
        let err = run_git_with_timeout(
            &tmp,
            &["-c", "alias.hang=!sleep 60", "hang"],
            false,
            Duration::from_millis(250),
        )
        .expect_err("stalling git must time out");
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    struct ScratchDir(PathBuf);
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git_fixture(args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        for k in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            cmd.env_remove(k);
        }
        let out = cmd
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .expect("spawn git");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?} failed: {stderr}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn materialize_git_refuses_non_repo_subdir_inside_parent_git_repo() {
        let base = std::env::temp_dir().join(format!("fleetd-ackbg-fence-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let _guard = ScratchDir(base.clone());

        let origin = base.join("origin.git");
        let parent = base.join("parent");
        let subdir = parent.join("not-a-repo");
        let linked = base.join("linked-wt");
        let origin_s = origin.to_string_lossy().into_owned();
        let parent_s = parent.to_string_lossy().into_owned();
        let linked_s = linked.to_string_lossy().into_owned();

        git_fixture(&["init", "--bare", "-q", &origin_s]);
        git_fixture(&["-c", "init.defaultBranch=main", "init", "-q", &parent_s]);
        fs::write(parent.join("README"), "ok\n").unwrap();
        git_fixture(&["-C", &parent_s, "add", "README"]);
        git_fixture(&[
            "-C",
            &parent_s,
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "init",
        ]);
        git_fixture(&["-C", &parent_s, "remote", "add", "origin", &origin_s]);
        git_fixture(&["-C", &parent_s, "push", "-q", "origin", "main"]);
        let sha = git_fixture(&["-C", &parent_s, "rev-parse", "HEAD"]);
        fs::create_dir_all(&subdir).unwrap();
        git_fixture(&["-C", &parent_s, "worktree", "add", "--detach", "-q", &linked_s, &sha]);

        match materialize_git(&subdir, Some(&sha), REF) {
            Ok(mat) => {
                release_git(&parent, &mat.tree);
                panic!(
                    "materialize_git on non-repo subdir {} must not walk up to parent repo {}",
                    subdir.display(),
                    parent.display()
                );
            }
            Err(err) => {
                assert!(
                    err.contains("not a git repository"),
                    "expected explicit non-repo refusal, got: {err}"
                );
            }
        }

        // Positive controls: real checkout root and linked worktree (.git file) still materialize.
        for valid in [&parent, &linked] {
            let mat = materialize_git(valid, Some(&sha), REF)
                .unwrap_or_else(|e| panic!("valid repo {} must materialize: {e}", valid.display()));
            assert_eq!(mat.sha, sha);
            assert!(mat.tree.join("README").is_file());
            release_git(valid, &mat.tree);
            assert!(!mat.tree.exists(), "release_git must remove materialized tree");
        }
    }

    #[test]
    fn admit_enforces_proved_identity_integrator_and_owner_case_insensitively() {
        let unproved = CallerContext { name: "alice".into(), principal_id: Some("  ".into()) };
        assert!(admit(&unproved, "alice", &[], "act").unwrap().contains("no proved identity"));
        let owner = CallerContext { name: "Owner".into(), principal_id: Some("p-1".into()) };
        assert_eq!(admit(&owner, "integ", &["owner".into()], "act"), None);
        let denied = CallerContext { name: "bob".into(), principal_id: Some("p-2".into()) };
        assert!(admit(&denied, "", &[], "act").unwrap().contains("seats.integrator_seat: unset"));
    }

    #[test]
    fn read_live_commit_prefers_front_manifest_and_falls_back_to_dir_name() {
        let base = std::env::temp_dir().join(format!("fleetd-ackbg-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let rel = base.join("releases").join("rel-2026");
        fs::create_dir_all(&rel).unwrap();
        let _guard = ScratchDir(base.clone());
        std::os::unix::fs::symlink(&rel, base.join("front")).unwrap();
        assert_eq!(read_live_commit(&base).as_deref(), Some("rel-2026"));
        let sha = "a".repeat(40);
        fs::write(rel.join("artifact-manifest.json"), serde_json::to_vec(&json!({"commit": sha})).unwrap()).unwrap();
        assert_eq!(read_live_commit(&base).as_deref(), Some(sha.as_str()));
    }
}
