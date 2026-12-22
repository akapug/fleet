//! Authorized fast-forward CAS git driver for the land door.
//!
//! All git commands run hermetically with `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`,
//! and stripped repository-selection environment variables. Publication enforces direct
//! first-parent descent, exact tree equality, and expected-old compare-and-swap without force push.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};

const SELECTION_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

const DIGEST_DOMAIN: &str = "fleetd-gates:land-door:selection-digest:v1";
const FALLBACK_AUTHOR_NAME: &str = "fleet-land-door";
const FALLBACK_AUTHOR_EMAIL: &str = "land-door@example.invalid";

/// One entry inspected from a git tree for a requested selection or toolchain path.
/// Absent requested paths are recorded with `mode_octal = "000000"` and `blob_oid = None`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TreeEntry {
    pub path: String,
    pub mode_octal: String,
    pub blob_oid: Option<String>,
}

/// A composed merge commit whose first parent is `base` and whose tree is `tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposedCommit {
    pub commit: String,
    pub tree: String,
    pub base: String,
}

/// Outcome of publishing a composed commit onto a destination ref via fast-forward CAS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishResult {
    Published {
        commit: String,
        tree: String,
        base: String,
    },
    CasMoved {
        expected_base: String,
        observed_base: String,
    },
    DescendantMismatch,
    TreeMismatch,
    /// The destination ref could not be read after the push.
    Unconfirmed { accepted: bool, reason: String },
    Error(String),
}

/// Outcome of publishing via an explicit `land.doorUrl` transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoorPublishResult {
    Published {
        commit: String,
        tree: String,
        base: String,
    },
    CasMoved {
        expected_base: String,
        observed_base: String,
    },
    DoorMismatch {
        observed_base: String,
    },
    DescendantMismatch,
    TreeMismatch,
    /// As PublishResult::Unconfirmed, for a push through the door.
    Unconfirmed { accepted: bool, reason: String },
    Error(String),
}

/// Outcome of reconciling an in-flight publish intent against the live canonical destination ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileOutcome {
    AlreadyPublished { live_oid: String },
    Moved { live_oid: String },
    PendingSafeToRetry,
}

/// Reconciliation could not settle the pending publish intent.
#[derive(Debug)]
pub enum ReconcileError {
    Driver(String),
    UnknownAncestry {
        live_oid: String,
        ancestry: String,
        fetch_failure: Option<String>,
    },
}

impl fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Driver(message) => f.write_str(message),
            Self::UnknownAncestry {
                live_oid,
                ancestry,
                fetch_failure,
            } => {
                write!(
                    f,
                    "publish intent still pending: ancestry of {live_oid} is unknown: {ancestry}"
                )?;
                if let Some(failure) = fetch_failure {
                    write!(f, "; {failure}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ReconcileError {}

impl From<String> for ReconcileError {
    fn from(message: String) -> Self {
        Self::Driver(message)
    }
}

impl From<ReconcileError> for String {
    fn from(error: ReconcileError) -> Self {
        error.to_string()
    }
}

fn is_git_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
}

fn is_sha1_40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
}

fn valid_target_ref(target_ref: &str) -> bool {
    let Some(rest) = target_ref.strip_prefix("refs/") else {
        return false;
    };
    if rest.is_empty()
        || target_ref.ends_with('/')
        || target_ref.ends_with('.')
        || target_ref.contains("//")
        || target_ref.contains("..")
        || target_ref.contains("@{")
        || target_ref.bytes().any(|b| b <= 0x20 || b == 0x7f || b":?*[\\~^".contains(&b))
    {
        return false;
    }
    rest.split('/')
        .all(|seg| !seg.is_empty() && !seg.starts_with('.') && !seg.ends_with(".lock"))
}

fn git_with_inherited_config(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .arg("-C")
        .arg(repo)
        .args(args);
    for name in SELECTION_ENV {
        cmd.env_remove(name);
    }
    cmd
}

fn git_cmd(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = git_with_inherited_config(repo, args);
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

struct GitOut {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
    /// The call missed its deadline and was killed: a push that timed out may
    /// still have been accepted, so its nonzero exit is never a plain failure.
    timed_out: bool,
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn take(mut self) -> Option<std::process::Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(super) fn wait_with_stdin(
    child: std::process::Child,
    stdin_bytes: Option<&[u8]>,
    write_ctx: &str,
    wait_ctx: &str,
) -> Result<std::process::Output, String> {
    let Some(bytes) = stdin_bytes else {
        return child
            .wait_with_output()
            .map_err(|e| format!("{wait_ctx}: {e}"));
    };
    let mut guard = ChildGuard(Some(child));
    let pipe = guard
        .0
        .as_mut()
        .and_then(|child| child.stdin.take())
        .ok_or_else(|| format!("{write_ctx}: missing stdin pipe"))?;
    std::thread::scope(|scope| {
        // Keep draining both output pipes while writing. The writer closes stdin on return.
        let writer = std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                let mut pipe = pipe;
                pipe.write_all(bytes)
            })
            .map_err(|e| format!("{write_ctx}: failed to start stdin writer: {e}"))?;
        let output = guard
            .take()
            .ok_or_else(|| format!("{wait_ctx}: missing child"))?
            .wait_with_output();
        let written = writer
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("stdin writer panicked")));
        match (output, written) {
            (Ok(output), Ok(())) => Ok(output),
            (Ok(output), Err(e)) => Err(format!(
                "{write_ctx}: {e}; git {}; stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            (Err(e), Ok(())) => Err(format!("{wait_ctx}: {e}")),
            (Err(wait), Err(write)) => Err(format!("{wait_ctx}: {wait}; {write_ctx}: {write}")),
        }
    })
}

fn run_git(repo: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Result<GitOut, String> {
    let mut cmd = git_cmd(repo, args);
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git {:?}: {e}", args))?;

    let output = wait_with_stdin(
        child,
        stdin_bytes,
        &format!("failed writing stdin to git {:?}", args),
        &format!("failed waiting for git {:?}", args),
    )?;

    Ok(GitOut {
        code: output.status.code().unwrap_or(-1),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        timed_out: false,
    })
}

fn rev_parse_verify(repo: &Path, spec: &str) -> Result<String, String> {
    if spec.is_empty() || spec.starts_with('-') {
        return Err(format!("invalid git revision spec: {spec:?}"));
    }
    let out = run_git(repo, &["rev-parse", "--verify", "--quiet", spec], None)?;
    if out.code != 0 {
        return Err(format!("git rev-parse --verify {spec} failed: {}", out.stderr));
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !is_git_oid(&oid) {
        return Err(format!("rev-parse {spec} returned non-oid {oid:?}"));
    }
    Ok(oid)
}

fn normalize_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains(['\0', '\n', '\r']) {
        return Err(format!("invalid tree path {raw:?}"));
    }
    let mut p = raw.trim_start_matches("./");
    while p.len() > 1 && p.ends_with('/') {
        p = &p[..p.len() - 1];
    }
    if p.is_empty() {
        return Ok(".".to_owned());
    }
    if p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
        return Err(format!("path escapes repository root: {raw:?}"));
    }
    Ok(p.to_owned())
}

/// Inspect exact `(path, mode_octal, Option<blob_oid>)` entries via `git ls-tree -r -z`.
///
/// Covers file modes, blob OIDs, and explicit absence markers (`mode_octal = "000000"`,
/// `blob_oid = None`) for any requested path absent from `commit_or_tree`.
pub fn inspect_tree_entries(
    repo: &Path,
    commit_or_tree: &str,
    paths: &[&str],
) -> Result<Vec<TreeEntry>, String> {
    if commit_or_tree.is_empty() || commit_or_tree.starts_with('-') {
        return Err(format!("invalid commit_or_tree: {commit_or_tree:?}"));
    }
    let tree_oid = rev_parse_verify(repo, &format!("{commit_or_tree}^{{tree}}"))?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }

    let mut requested = Vec::with_capacity(paths.len());
    let mut seen = HashSet::new();
    for &raw in paths {
        let norm = normalize_path(raw)?;
        if seen.insert(norm.clone()) {
            requested.push(norm);
        }
    }
    requested.sort();

    let mut args: Vec<&str> = Vec::with_capacity(4 + requested.len());
    args.push("ls-tree");
    args.push("-r");
    args.push("-z");
    args.push(&tree_oid);
    args.push("--");
    for req in &requested {
        args.push(req.as_str());
    }

    let out = run_git(repo, &args, None)?;
    if out.code != 0 {
        return Err(format!("git ls-tree failed: {}", out.stderr));
    }

    let mut entries: BTreeMap<String, TreeEntry> = BTreeMap::new();
    for record in out.stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let line = std::str::from_utf8(record)
            .map_err(|_| "git ls-tree returned non-UTF-8 path".to_owned())?;
        let (meta, path) = line
            .split_once('\t')
            .ok_or_else(|| format!("malformed ls-tree line: {line:?}"))?;
        let parts: Vec<&str> = meta.split(' ').collect();
        let [mode, _kind, oid] = parts.as_slice() else {
            return Err(format!("malformed ls-tree metadata: {meta:?}"));
        };
        if !is_git_oid(oid) {
            return Err(format!("invalid ls-tree oid {oid:?} for {path:?}"));
        }
        entries.insert(
            path.to_owned(),
            TreeEntry {
                path: path.to_owned(),
                mode_octal: (*mode).to_owned(),
                blob_oid: Some((*oid).to_owned()),
            },
        );
    }

    // Record explicit absence for any requested path that matched no entry.
    for req in requested {
        let matched = if req == "." {
            !entries.is_empty()
        } else {
            let prefix = format!("{req}/");
            entries
                .keys()
                .any(|k| k == &req || k.starts_with(prefix.as_str()))
        };
        if !matched {
            entries.insert(
                req.clone(),
                TreeEntry {
                    path: req,
                    mode_octal: "000000".to_owned(),
                    blob_oid: None,
                },
            );
        }
    }

    Ok(entries.into_values().collect())
}

fn push_len_prefixed(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(value.len().to_string().as_bytes());
    buf.push(b':');
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
}

fn push_entries(buf: &mut Vec<u8>, section: &str, entries: &[TreeEntry]) {
    push_len_prefixed(buf, section);
    push_len_prefixed(buf, &entries.len().to_string());
    for entry in entries {
        push_len_prefixed(buf, &entry.path);
        push_len_prefixed(buf, &entry.mode_octal);
        match &entry.blob_oid {
            Some(oid) => {
                push_len_prefixed(buf, "present");
                push_len_prefixed(buf, oid);
            }
            None => {
                push_len_prefixed(buf, "absent");
            }
        }
    }
}

/// Compute a canonical SHA-256 selection digest over sorted `(path, mode, presence/blob_oid)`
/// for `selection_paths` and `toolchain_paths`, plus `gate_env_digest` and a pinned 40-hex
/// `prior_commit_pin` (refusing any non-40-hex pin).
pub fn compute_selection_digest(
    repo: &Path,
    tree_oid: &str,
    selection_paths: &[&str],
    toolchain_paths: &[&str],
    gate_env_digest: &str,
    manifest_commit_pin: &str,
) -> Result<String, String> {
    if !is_sha1_40(manifest_commit_pin) {
        return Err(format!(
            "manifest_commit_pin must be a 40-char lowercase hex SHA-1, got {manifest_commit_pin:?}"
        ));
    }
    if !is_git_oid(tree_oid) {
        return Err(format!("tree_oid must be a full git OID, got {tree_oid:?}"));
    }

    let resolved_tree = rev_parse_verify(repo, &format!("{tree_oid}^{{tree}}"))?;
    let selection = inspect_tree_entries(repo, &resolved_tree, selection_paths)?;
    let toolchain = inspect_tree_entries(repo, &resolved_tree, toolchain_paths)?;

    let mut payload = Vec::with_capacity(512);
    push_len_prefixed(&mut payload, DIGEST_DOMAIN);
    push_len_prefixed(&mut payload, manifest_commit_pin);
    push_len_prefixed(&mut payload, gate_env_digest);
    push_entries(&mut payload, "selection", &selection);
    push_entries(&mut payload, "toolchain", &toolchain);

    Ok(sha256_hex(&payload))
}

fn repo_has_identity(repo: &Path) -> bool {
    let name = run_git(repo, &["config", "--get", "user.name"], None);
    let email = run_git(repo, &["config", "--get", "user.email"], None);
    matches!(
        (name, email),
        (Ok(n), Ok(e))
            if n.code == 0
                && e.code == 0
                && !String::from_utf8_lossy(&n.stdout).trim().is_empty()
                && !String::from_utf8_lossy(&e.stdout).trim().is_empty()
    )
}

fn commit_tree(
    repo: &Path,
    tree_oid: &str,
    parents: &[&str],
    message: &str,
) -> Result<String, String> {
    let mut cmd = git_cmd(repo, &["commit-tree", tree_oid]);
    for parent in parents {
        cmd.arg("-p").arg(parent);
    }
    cmd.arg("-F").arg("-");
    if !repo_has_identity(repo) {
        cmd.env("GIT_AUTHOR_NAME", FALLBACK_AUTHOR_NAME)
            .env("GIT_AUTHOR_EMAIL", FALLBACK_AUTHOR_EMAIL)
            .env("GIT_COMMITTER_NAME", FALLBACK_AUTHOR_NAME)
            .env("GIT_COMMITTER_EMAIL", FALLBACK_AUTHOR_EMAIL);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git commit-tree: {e}"))?;
    let output = wait_with_stdin(
        child,
        Some(message.as_bytes()),
        "failed writing commit message",
        "failed waiting for git commit-tree",
    )?;
    if !output.status.success() {
        return Err(format!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !is_git_oid(&oid) {
        return Err(format!("git commit-tree returned invalid oid: {oid:?}"));
    }
    Ok(oid)
}

/// Compose a merge commit onto `base_sha` incorporating all `tips` without touching any worktree.
///
/// Guarantees `git rev-parse <composed>^1 == base_sha` and verifies `<composed>^{tree}`.
pub fn compose_merge_commit(
    repo: &Path,
    base_sha: &str,
    tips: &[&str],
    message: &str,
) -> Result<ComposedCommit, String> {
    if tips.is_empty() {
        return Err("compose_merge_commit requires at least one tip".to_owned());
    }
    let base = rev_parse_verify(repo, &format!("{base_sha}^{{commit}}"))?;

    let mut resolved_tips = Vec::with_capacity(tips.len());
    for &tip in tips {
        resolved_tips.push(rev_parse_verify(repo, &format!("{tip}^{{commit}}"))?);
    }

    let mut current_commit = base.clone();
    let mut final_tree = String::new();
    for (idx, tip) in resolved_tips.iter().enumerate() {
        let out = run_git(
            repo,
            &["merge-tree", "--write-tree", "--no-messages", &current_commit, tip],
            None,
        )?;
        if out.code != 0 {
            let detail = String::from_utf8_lossy(&out.stdout);
            return Err(format!(
                "merge conflict composing {tip} onto {current_commit}: {} {}",
                out.stderr,
                detail.trim()
            ));
        }
        let tree_oid = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        if !is_git_oid(&tree_oid) {
            return Err(format!("git merge-tree returned invalid tree: {tree_oid:?}"));
        }
        final_tree = tree_oid;
        if idx + 1 < resolved_tips.len() {
            current_commit =
                commit_tree(repo, &final_tree, &[&current_commit, tip], "intermediate")?;
        }
    }

    let mut parents = Vec::with_capacity(1 + resolved_tips.len());
    parents.push(base.clone());
    for tip in &resolved_tips {
        if !parents.contains(tip) {
            parents.push(tip.clone());
        }
    }
    let parent_refs: Vec<&str> = parents.iter().map(String::as_str).collect();
    let composed = commit_tree(repo, &final_tree, &parent_refs, message)?;

    let verified_first_parent = rev_parse_verify(repo, &format!("{composed}^1"))?;
    if verified_first_parent != base {
        return Err(format!(
            "composed commit {composed}^1 is {verified_first_parent}, expected {base}"
        ));
    }
    let verified_tree = rev_parse_verify(repo, &format!("{composed}^{{tree}}"))?;
    if verified_tree != final_tree {
        return Err(format!(
            "composed commit {composed}^{{tree}} is {verified_tree}, expected {final_tree}"
        ));
    }

    Ok(ComposedCommit {
        commit: composed,
        tree: verified_tree,
        base,
    })
}

fn is_local_git_repo(dest_repo: &Path) -> bool {
    dest_repo.exists()
        && run_git(dest_repo, &["rev-parse", "--git-dir"], None)
            .map(|o| o.code == 0)
            .unwrap_or(false)
}

fn is_https_remote(dest_repo: &Path) -> bool {
    dest_repo
        .to_str()
        .is_some_and(|s| s.starts_with("https://") || s.starts_with("http://"))
}

fn git_timeout(key: &str, max: u64, default: u64) -> Duration {
    let s = std::env::var(key)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| (1..=max).contains(&v))
        .unwrap_or(default);
    Duration::from_secs(s)
}

fn remote_git_timeout() -> Duration {
    git_timeout("LAND_DOOR_GIT_S", 3600, 120)
}

// One budget per canonical observation, including any fetch for ancestry.
fn readback_timeout() -> Duration {
    git_timeout("LAND_PUSH_READBACK_S", 60, 10)
}

fn run_git_remote(
    repo: &Path,
    dest_repo: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<GitOut, String> {
    // Only HTTP(S) inherits the credential helper. Bound other transports too.
    let mut cmd = if is_https_remote(dest_repo) {
        git_with_inherited_config(repo, args)
    } else {
        git_cmd(repo, args)
    };
    let bounded = fleetd_infra::child::bounded(&mut cmd, None, timeout)
        .map_err(|e| format!("failed to run git {:?}: {e}", args))?;
    if bounded.status.is_none() {
        return Ok(GitOut {
            code: -1,
            stdout: bounded.out,
            stderr: format!("timed out after {}s", timeout.as_secs()),
            timed_out: true,
        });
    }
    Ok(GitOut {
        code: bounded.status.and_then(|s| s.code()).unwrap_or(-1),
        stdout: bounded.out,
        stderr: String::from_utf8_lossy(&bounded.err).trim().to_owned(),
        timed_out: false,
    })
}

fn verify_first_parent_chain(
    work_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
) -> bool {
    if let Ok(parent1) = rev_parse_verify(work_repo, &format!("{composed_commit}^1")) {
        if parent1 == expected_base {
            return true;
        }
    } else {
        return false;
    }
    let range = format!("{expected_base}..{composed_commit}");
    let Ok(out) = run_git(work_repo, &["rev-list", "--first-parent", &range], None) else {
        return false;
    };
    if out.code != 0 {
        return false;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(oldest) = stdout.lines().last().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    rev_parse_verify(work_repo, &format!("{oldest}^1"))
        .map(|p| p == expected_base)
        .unwrap_or(false)
}

fn valid_remote_dest(p: &Path) -> Result<&str, String> {
    let s = p.to_str().ok_or_else(|| "destination path is not valid UTF-8".to_owned())?;
    if s.is_empty() || s.starts_with('-') || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid remote destination: {s:?}"));
    }
    Ok(s)
}

fn read_ref_oid(
    dest_repo: &Path,
    work_repo: &Path,
    target_ref: &str,
    timeout: Duration,
) -> Result<String, String> {
    if is_local_git_repo(dest_repo) {
        return rev_parse_verify(dest_repo, &format!("{target_ref}^{{commit}}"));
    }
    let dest_str = valid_remote_dest(dest_repo)?;
    let out = run_git_remote(
        work_repo,
        dest_repo,
        &["ls-remote", "--refs", "--end-of-options", dest_str, target_ref],
        timeout,
    )?;
    if out.code != 0 {
        return Err(format!("git ls-remote failed: {}", out.stderr));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        if let Some((oid, refname)) = line.split_once('\t') {
            if refname.trim() == target_ref && is_git_oid(oid.trim()) {
                return Ok(oid.trim().to_owned());
            }
        }
    }
    Err(format!("ref {target_ref} not found on destination"))
}

fn transfer_objects_local(
    work_repo: &Path,
    dest_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
) -> Result<(), String> {
    let rev_list = run_git(
        work_repo,
        &["rev-list", "--objects", composed_commit, "--not", expected_base],
        None,
    )?;
    if rev_list.code != 0 {
        return Err(format!("git rev-list --objects failed: {}", rev_list.stderr));
    }
    let pack = run_git(
        work_repo,
        &["pack-objects", "--stdout", "-q"],
        Some(&rev_list.stdout),
    )?;
    if pack.code != 0 {
        return Err(format!("git pack-objects failed: {}", pack.stderr));
    }
    let unpack = run_git(dest_repo, &["unpack-objects", "-q"], Some(&pack.stdout))?;
    if unpack.code != 0 {
        return Err(format!("git unpack-objects failed: {}", unpack.stderr));
    }
    let present = run_git(
        dest_repo,
        &["cat-file", "-e", &format!("{composed_commit}^{{commit}}")],
        None,
    )?;
    if present.code != 0 {
        return Err(format!(
            "destination missing commit {composed_commit} after object transfer: {}",
            present.stderr
        ));
    }
    Ok(())
}

pub const RELEASE_FOLLOW_UNIT: &str = "fleet-release-follow.service";

pub fn kick_release_follow() -> Result<(), String> {
    kick_release_follow_via("systemctl")
}

/// [`kick_release_follow`] with the systemctl binary named, so a test can point it at a stub.
/// The wait is bounded at 5 s: `--no-block` does not help when the user manager itself does not
/// answer, and a landing already on main must never hang the door driver on it.
pub fn kick_release_follow_via(systemctl: &str) -> Result<(), String> {
    let mut cmd = Command::new(systemctl);
    cmd.args(["--user", "start", "--no-block", RELEASE_FOLLOW_UNIT]);
    let answer = fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(5))
        .map_err(|e| format!("spawn {systemctl}: {e}"))?;
    if !answer.finished() {
        return Err("no answer in 5 s".to_owned());
    }
    if answer.ok() {
        Ok(())
    } else {
        Err(format!(
            "{systemctl} rc={:?}: {}",
            answer.status.and_then(|s| s.code()),
            answer.err_text().trim()
        ))
    }
}

/// Parameters for persisting a v1 NOTARY receipt after a green trunk publish.
#[derive(Clone, Debug)]
pub struct LandReceipt<'a> {
    pub base: &'a str,
    pub head: &'a str,
    pub expected_tree: Option<&'a str>,
    pub trunk_ref: &'a str,
    pub destination: &'a str,
    pub entry: &'a str,
    pub policy: &'a str,
    pub verdict: &'a str,
    pub modules: Vec<String>,
    pub ran: Vec<String>,
    pub at: f64,
}

/// Write a v1 NOTARY receipt (`<git-common-dir>/fleet-push-verdicts/<head>.json`) for a published
/// trunk commit using the shared `pushtests::retry::keep_verdict` path (`<fab_home>/_global/push-verdict.key`).
/// Resolves `base^{tree}` and `head^{tree}` directly from `work_repo` and fails closed if `expected_tree`
/// disagrees with `head^{tree}`.
pub fn write_land_receipt(
    work_repo: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    receipt: &LandReceipt<'_>,
) -> Result<std::path::PathBuf, String> {
    write_land_receipt_with_parts(work_repo, fleet_home, fab_home, receipt, None)
}

/// Same as [`write_land_receipt`], optionally including verified part outcomes from
/// `<verdict_store>/trees/<tree>.json` in the MAC-signed v1 NOTARY receipt.
pub fn write_land_receipt_with_parts(
    work_repo: &Path,
    fleet_home: &Path,
    fab_home: &Path,
    receipt: &LandReceipt<'_>,
    parts: Option<&BTreeMap<String, super::super::pushtests::tree_verdict::PartVerdict>>,
) -> Result<std::path::PathBuf, String> {
    if !is_git_oid(receipt.base) {
        return Err(format!("invalid base OID: {:?}", receipt.base));
    }
    if !is_git_oid(receipt.head) {
        return Err(format!("invalid head OID: {:?}", receipt.head));
    }
    if !valid_target_ref(receipt.trunk_ref) {
        return Err(format!("invalid trunk_ref: {:?}", receipt.trunk_ref));
    }
    if !receipt.at.is_finite() {
        return Err("receipt timestamp must be finite".to_owned());
    }
    let base_tree = rev_parse_verify(work_repo, &format!("{}^{{tree}}", receipt.base))?;
    let head_tree = rev_parse_verify(work_repo, &format!("{}^{{tree}}", receipt.head))?;
    if let Some(expected) = receipt.expected_tree {
        if expected != head_tree {
            return Err(format!(
                "head {} tree is {head_tree}, expected {expected}",
                receipt.head
            ));
        }
    }
    let stored = super::super::pushtests::retry::StoredVerdict {
        base: receipt.base.to_owned(),
        head: receipt.head.to_owned(),
        base_tree,
        tree: head_tree,
        verdict: receipt.verdict.to_owned(),
        reds: Vec::new(),
        moved: false,
        at: receipt.at,
        modules: receipt.modules.clone(),
        ran: receipt.ran.clone(),
        destination: receipt.destination.to_owned(),
        trunk_ref: receipt.trunk_ref.to_owned(),
        entry: receipt.entry.to_owned(),
        policy: receipt.policy.to_owned(),
    };
    super::super::pushtests::retry::keep_verdict_with_parts(
        work_repo, fleet_home, fab_home, &stored, parts,
    )
}

/// Publish `composed_commit` onto `target_ref` using strict fast-forward expected-old CAS.
///
/// Refuses before touching `target_ref` if `composed_commit^1 != expected_base` or
/// `composed_commit^{tree} != expected_tree`.
pub fn publish_fast_forward_cas(
    dest_repo: &Path,
    work_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
    expected_tree: &str,
    target_ref: &str,
) -> PublishResult {
    publish_fast_forward_cas_inner(
        dest_repo,
        work_repo,
        expected_base,
        composed_commit,
        expected_tree,
        target_ref,
        false,
        || {},
    )
}

/// Same as [`publish_fast_forward_cas`], invoking `before_publish` immediately between the
/// pre-check ref read and the final ref update/push (deterministic TOCTOU race hook for teeth).
pub fn publish_fast_forward_cas_with_hook<F: FnOnce()>(
    dest_repo: &Path,
    work_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
    expected_tree: &str,
    target_ref: &str,
    before_publish: F,
) -> PublishResult {
    publish_fast_forward_cas_inner(
        dest_repo,
        work_repo,
        expected_base,
        composed_commit,
        expected_tree,
        target_ref,
        false,
        before_publish,
    )
}

/// Publish a verified first-parent chain (`expected_base <- ... <- composed_commit`) onto
/// `target_ref` using strict fast-forward expected-old CAS without force push.
pub fn publish_fast_forward_cas_chain(
    dest_repo: &Path,
    work_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
    expected_tree: &str,
    target_ref: &str,
) -> PublishResult {
    publish_fast_forward_cas_inner(
        dest_repo,
        work_repo,
        expected_base,
        composed_commit,
        expected_tree,
        target_ref,
        true,
        || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_fast_forward_cas_inner<F: FnOnce()>(
    dest_repo: &Path,
    work_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
    expected_tree: &str,
    target_ref: &str,
    allow_chain: bool,
    before_publish: F,
) -> PublishResult {
    if !is_git_oid(expected_base) {
        return PublishResult::Error(format!("invalid expected_base OID: {expected_base:?}"));
    }
    if !is_git_oid(composed_commit) {
        return PublishResult::Error(format!("invalid composed_commit OID: {composed_commit:?}"));
    }
    if !is_git_oid(expected_tree) {
        return PublishResult::Error(format!("invalid expected_tree OID: {expected_tree:?}"));
    }
    if !valid_target_ref(target_ref) {
        return PublishResult::Error(format!("invalid target_ref: {target_ref:?}"));
    }

    if let Err(e) = rev_parse_verify(work_repo, &format!("{composed_commit}^{{commit}}")) {
        return PublishResult::Error(e);
    }

    if allow_chain {
        if !verify_first_parent_chain(work_repo, expected_base, composed_commit) {
            return PublishResult::DescendantMismatch;
        }
    } else {
        match rev_parse_verify(work_repo, &format!("{composed_commit}^1")) {
            Ok(parent1) if parent1 == expected_base => {}
            _ => return PublishResult::DescendantMismatch,
        }
    }

    match rev_parse_verify(work_repo, &format!("{composed_commit}^{{tree}}")) {
        Ok(tree) if tree == expected_tree => {}
        Ok(_) => return PublishResult::TreeMismatch,
        Err(e) => return PublishResult::Error(e),
    }

    let observed_base = match read_ref_oid(dest_repo, work_repo, target_ref, remote_git_timeout()) {
        Ok(oid) => oid,
        Err(e) => return PublishResult::Error(e),
    };
    if observed_base != expected_base {
        return PublishResult::CasMoved {
            expected_base: expected_base.to_owned(),
            observed_base,
        };
    }

    before_publish();

    if is_local_git_repo(dest_repo) {
        if let Err(e) =
            transfer_objects_local(work_repo, dest_repo, expected_base, composed_commit)
        {
            return PublishResult::Error(e);
        }
        let upd = match run_git(
            dest_repo,
            &["update-ref", target_ref, composed_commit, expected_base],
            None,
        ) {
            Ok(out) => out,
            Err(e) => return PublishResult::Error(e),
        };
        if upd.code != 0 {
            if let Ok(live) = read_ref_oid(dest_repo, work_repo, target_ref, readback_timeout()) {
                if live != expected_base {
                    return PublishResult::CasMoved {
                        expected_base: expected_base.to_owned(),
                        observed_base: live,
                    };
                }
            }
            return PublishResult::Error(format!("git update-ref failed: {}", upd.stderr));
        }
    } else {
        let dest_str = match valid_remote_dest(dest_repo) {
            Ok(s) => s,
            Err(e) => return PublishResult::Error(e),
        };
        let refspec = format!("{composed_commit}:{target_ref}");
        let pushed = match run_git_remote(
            work_repo,
            dest_repo,
            &["push", "-q", "--end-of-options", dest_str, &refspec],
            remote_git_timeout(),
        ) {
            Ok(out) => out,
            Err(e) => return PublishResult::Error(e),
        };
        if pushed.code != 0 {
            match read_ref_oid(dest_repo, work_repo, target_ref, readback_timeout()) {
                // The push reported failure but the ref already holds the tip: it landed.
                Ok(live) if live == composed_commit => {
                    return PublishResult::Published {
                        commit: composed_commit.to_owned(),
                        tree: expected_tree.to_owned(),
                        base: expected_base.to_owned(),
                    };
                }
                Ok(live) if live != expected_base => {
                    return PublishResult::CasMoved {
                        expected_base: expected_base.to_owned(),
                        observed_base: live,
                    };
                }
                // A killed push may still have been accepted: when the ref cannot
                // be re-read the outcome is unconfirmed, never a false "unchanged".
                Err(e) if pushed.timed_out => {
                    return PublishResult::Unconfirmed {
                        accepted: false,
                        reason: format!(
                            "git push timed out ({}); the ref could not be re-read: {e}",
                            pushed.stderr
                        ),
                    };
                }
                _ => {
                    return PublishResult::Error(format!("git push failed: {}", pushed.stderr));
                }
            }
        }
    }

    match verify_accepted(dest_repo, work_repo, target_ref, expected_base, composed_commit) {
        Ok(None) => PublishResult::Published {
            commit: composed_commit.to_owned(),
            tree: expected_tree.to_owned(),
            base: expected_base.to_owned(),
        },
        Ok(Some(live)) => PublishResult::Error(format!(
            "post-publish ref verification mismatch for {target_ref}: observed {live}, expected {composed_commit}"
        )),
        Err(e) => PublishResult::Unconfirmed {
            accepted: true,
            reason: format!("post-publish ref verification read failed for {target_ref}: {e}"),
        },
    }
}

/// Return a proven mismatch, or None for a verified publication. An advanced
/// remote ref needs ancestry proof: leave that fetch to the caller's reconcile.
fn verify_accepted(
    dest: &Path,
    work: &Path,
    target: &str,
    base: &str,
    commit: &str,
) -> Result<Option<String>, String> {
    if is_local_git_repo(dest) {
        return match reconcile_post_crash(dest, target, base, commit)? {
            ReconcileOutcome::AlreadyPublished { .. } => Ok(None),
            ReconcileOutcome::Moved { live_oid } => Ok(Some(live_oid)),
            ReconcileOutcome::PendingSafeToRetry => Ok(Some(base.to_owned())),
        };
    }
    let live = read_ref_oid(dest, work, target, readback_timeout())?;
    if live == commit {
        Ok(None)
    } else if live == base {
        Ok(Some(live))
    } else {
        Err(format!("ancestry of {live} not yet verified"))
    }
}

/// Publish via an explicit `land.doorUrl` using plain fast-forward `git push -q`, then verify
/// `target_ref` on canonical `dest_repo` now contains `composed_commit`.
#[allow(clippy::too_many_arguments)]
pub fn publish_via_door_url(
    dest_repo: &Path,
    door_url: &Path,
    work_repo: &Path,
    expected_base: &str,
    composed_commit: &str,
    expected_tree: &str,
    target_ref: &str,
    allow_chain: bool,
) -> DoorPublishResult {
    if !is_git_oid(expected_base) {
        return DoorPublishResult::Error(format!("invalid expected_base OID: {expected_base:?}"));
    }
    if !is_git_oid(composed_commit) {
        return DoorPublishResult::Error(format!(
            "invalid composed_commit OID: {composed_commit:?}"
        ));
    }
    if !is_git_oid(expected_tree) {
        return DoorPublishResult::Error(format!("invalid expected_tree OID: {expected_tree:?}"));
    }
    if !valid_target_ref(target_ref) {
        return DoorPublishResult::Error(format!("invalid target_ref: {target_ref:?}"));
    }
    let door_str = match valid_remote_dest(door_url) {
        Ok(s) => s,
        Err(e) => return DoorPublishResult::Error(e),
    };

    if let Err(e) = rev_parse_verify(work_repo, &format!("{composed_commit}^{{commit}}")) {
        return DoorPublishResult::Error(e);
    }
    if allow_chain {
        if !verify_first_parent_chain(work_repo, expected_base, composed_commit) {
            return DoorPublishResult::DescendantMismatch;
        }
    } else {
        match rev_parse_verify(work_repo, &format!("{composed_commit}^1")) {
            Ok(parent1) if parent1 == expected_base => {}
            _ => return DoorPublishResult::DescendantMismatch,
        }
    }
    match rev_parse_verify(work_repo, &format!("{composed_commit}^{{tree}}")) {
        Ok(tree) if tree == expected_tree => {}
        Ok(_) => return DoorPublishResult::TreeMismatch,
        Err(e) => return DoorPublishResult::Error(e),
    }

    let observed_base = match read_ref_oid(dest_repo, work_repo, target_ref, remote_git_timeout()) {
        Ok(oid) => oid,
        Err(e) => return DoorPublishResult::Error(e),
    };
    if observed_base != expected_base {
        return DoorPublishResult::CasMoved {
            expected_base: expected_base.to_owned(),
            observed_base,
        };
    }

    let refspec = format!("{composed_commit}:{target_ref}");
    let pushed = match run_git_remote(
        work_repo,
        door_url,
        &["push", "-q", "--end-of-options", door_str, &refspec],
        remote_git_timeout(),
    ) {
        Ok(out) => out,
        Err(e) => return DoorPublishResult::Error(e),
    };
    if pushed.code != 0 {
        match read_ref_oid(dest_repo, work_repo, target_ref, readback_timeout()) {
            // The push reported failure but the canonical ref already holds the
            // tip: it landed.
            Ok(live) if live == composed_commit => {
                return DoorPublishResult::Published {
                    commit: composed_commit.to_owned(),
                    tree: expected_tree.to_owned(),
                    base: expected_base.to_owned(),
                };
            }
            Ok(live) if live != expected_base => {
                return DoorPublishResult::CasMoved {
                    expected_base: expected_base.to_owned(),
                    observed_base: live,
                };
            }
            // A killed push may still have been accepted: when the ref cannot
            // be re-read the outcome is unconfirmed, never a false "unchanged".
            Err(e) if pushed.timed_out => {
                return DoorPublishResult::Unconfirmed {
                    accepted: false,
                    reason: format!(
                        "git push via door timed out ({}); the ref could not be re-read: {e}",
                        pushed.stderr
                    ),
                };
            }
            _ => {
                return DoorPublishResult::Error(format!(
                    "git push via door failed: {}",
                    pushed.stderr
                ));
            }
        }
    }

    match verify_accepted(dest_repo, work_repo, target_ref, expected_base, composed_commit) {
        Ok(None) => {}
        Ok(Some(observed_base)) => return DoorPublishResult::DoorMismatch { observed_base },
        Err(e) => {
            return DoorPublishResult::Unconfirmed {
                accepted: true,
                reason: format!("post-publish ref verification read failed for {target_ref}: {e}"),
            };
        }
    }

    DoorPublishResult::Published {
        commit: composed_commit.to_owned(),
        tree: expected_tree.to_owned(),
        base: expected_base.to_owned(),
    }
}

fn require_non_shallow_history(repo: &Path) -> Result<(), String> {
    let out = run_git(repo, &["rev-parse", "--is-shallow-repository"], None)?;
    match (out.code, out.stdout.as_slice()) {
        (0, b"false\n") => Ok(()),
        (0, b"true\n") => Err("repository history is shallow".to_owned()),
        (code, _) => Err(format!(
            "git rev-parse did not confirm history is non-shallow (exit {code}): {}",
            out.stderr
        )),
    }
}

fn require_readable_live_history(repo: &Path, live_oid: &str) -> Result<(), String> {
    require_non_shallow_history(repo)?;
    // Walk the commit objects themselves, not cached graph metadata. No walk output is needed.
    let status = git_cmd(
        repo,
        &[
            "-c",
            "core.commitGraph=false",
            "rev-list",
            "--quiet",
            "--missing=error",
            live_oid,
        ],
    )
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .map_err(|e| format!("git rev-list could not inspect {live_oid}: {e}"))?;
    if !status.success() {
        return Err(format!(
            "git rev-list could not read history of {live_oid}: {status}"
        ));
    }
    Ok(())
}

/// Reconcile an in-flight publish intent after a crash by inspecting the live canonical ref.
/// If negative ancestry cannot be confirmed, leave the intent pending with an error.
pub fn reconcile_post_crash(
    dest_repo: &Path,
    target_ref: &str,
    intent_expected_base: &str,
    intent_composed_commit: &str,
) -> Result<ReconcileOutcome, String> {
    if !is_git_oid(intent_expected_base) {
        return Err(format!(
            "invalid intent_expected_base OID: {intent_expected_base:?}"
        ));
    }
    if !is_git_oid(intent_composed_commit) {
        return Err(format!(
            "invalid intent_composed_commit OID: {intent_composed_commit:?}"
        ));
    }
    if !valid_target_ref(target_ref) {
        return Err(format!("invalid target_ref: {target_ref:?}"));
    }

    let live_oid = rev_parse_verify(dest_repo, &format!("{target_ref}^{{commit}}"))?;
    if live_oid == intent_composed_commit {
        return Ok(ReconcileOutcome::AlreadyPublished { live_oid });
    }
    if live_oid == intent_expected_base {
        return Ok(ReconcileOutcome::PendingSafeToRetry);
    }

    // A repo deepened during the probe must not retroactively validate a negative.
    let non_shallow_before_probe = require_non_shallow_history(dest_repo);
    let object = run_git(
        dest_repo,
        &["cat-file", "--batch-check=%(objecttype)"],
        Some(format!("{intent_composed_commit}\n").as_bytes()),
    )?;
    match (object.code, object.stdout.as_slice()) {
        (0, b"commit\n") => {
            let anc = run_git(
                dest_repo,
                &[
                    "merge-base",
                    "--is-ancestor",
                    intent_composed_commit,
                    &live_oid,
                ],
                None,
            )?;
            match anc.code {
                0 => return Ok(ReconcileOutcome::AlreadyPublished { live_oid }),
                1 if anc.stderr.is_empty() => (),
                code => {
                    return Err(format!(
                        "git merge-base --is-ancestor exited {code}: {}",
                        anc.stderr
                    ));
                }
            }
        }
        (0, reply)
            if object.stderr.is_empty()
                && reply == format!("{intent_composed_commit} missing\n").as_bytes() => {}
        (code, _) => {
            return Err(format!(
                "git cat-file did not verify commit or absence for {intent_composed_commit} (exit {code}): {}",
                object.stderr
            ));
        }
    }
    // Neither an absent object nor a negative ancestry answer is decisive in
    // truncated or unreadable history.
    non_shallow_before_probe?;
    require_readable_live_history(dest_repo, &live_oid)?;
    Ok(ReconcileOutcome::Moved { live_oid })
}

/// Reconcile an in-flight publish intent against either a local bare repo or a remote URL
/// (using `work_repo` for a single fetch and ancestry inspection for nonlocal destinations).
/// An error leaves the intent pending; no outcome has been proved.
pub fn reconcile_post_crash_with_work(
    dest_repo: &Path,
    work_repo: Option<&Path>,
    target_ref: &str,
    intent_expected_base: &str,
    intent_composed_commit: &str,
) -> Result<ReconcileOutcome, ReconcileError> {
    if is_local_git_repo(dest_repo) {
        return reconcile_post_crash(
            dest_repo,
            target_ref,
            intent_expected_base,
            intent_composed_commit,
        )
        .map_err(ReconcileError::from);
    }
    let work = work_repo.ok_or_else(|| {
        format!(
            "reconcile requires --work-repo for non-local destination {}",
            dest_repo.display()
        )
    })?;
    if !is_git_oid(intent_expected_base) {
        return Err(format!("invalid intent_expected_base OID: {intent_expected_base:?}").into());
    }
    if !is_git_oid(intent_composed_commit) {
        return Err(
            format!("invalid intent_composed_commit OID: {intent_composed_commit:?}").into(),
        );
    }
    if !valid_target_ref(target_ref) {
        return Err(format!("invalid target_ref: {target_ref:?}").into());
    }
    // A second ls-remote may hang just like the first. Fetch the ref and its
    // history together. Never read shared FETCH_HEAD: another fetch in this
    // checkout could substitute an unrelated commit between fetch and proof.
    let dest_str = valid_remote_dest(dest_repo)?;
    let nonce = random_bytes::<16>().map_err(|e| format!("cannot name reconcile ref: {e}"))?;
    let probe = format!("refs/land-reconcile/{}", hex_encode(&nonce));
    let refspec = format!("{target_ref}:{probe}");
    let fetch = run_git_remote(
        work,
        dest_repo,
        &[
            "fetch", "-q", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head",
            "--end-of-options", dest_str, &refspec,
        ],
        readback_timeout(),
    )
    .map_err(|_| "git fetch did not complete".to_owned())?;
    // Clean up even when fetch timed out after writing the ref or verification failed.
    let observed = if fetch.code == 0 {
        rev_parse_verify(work, &format!("{probe}^{{commit}}"))
    } else {
        Err(format!("git fetch exited {}; publish intent still pending", fetch.code))
    };
    let cleanup = run_git(work, &["update-ref", "-d", &probe], None)?;
    let live_oid = observed?;
    if cleanup.code != 0 {
        return Err(format!("could not remove temporary reconcile ref {probe}").into());
    }
    if live_oid == intent_composed_commit {
        return Ok(ReconcileOutcome::AlreadyPublished { live_oid });
    }
    if live_oid == intent_expected_base {
        return Ok(ReconcileOutcome::PendingSafeToRetry);
    }
    let non_shallow_before_probe = require_non_shallow_history(work);
    let ancestry = run_git(
        work,
        &[
            "merge-base",
            "--is-ancestor",
            intent_composed_commit,
            &live_oid,
        ],
        None,
    );
    classify_remote_ancestry(live_oid, Ok(fetch), ancestry, |oid| {
        non_shallow_before_probe?;
        require_readable_live_history(work, oid)
    })
}

fn classify_remote_ancestry(
    live_oid: String,
    fetch: Result<GitOut, String>,
    ancestry: Result<GitOut, String>,
    require_full_history: impl FnOnce(&str) -> Result<(), String>,
) -> Result<ReconcileOutcome, ReconcileError> {
    // Transport output and command errors can include the destination URL.
    let fetch_failure = match fetch {
        Ok(out) if out.code == 0 => None,
        Ok(out) => Some(format!("git fetch exited {}", out.code)),
        Err(_) => Some("git fetch did not complete".to_owned()),
    };
    // Cached objects can still prove publication after a failed fetch. A negative
    // needs a successful fetch and a complete, readable graph.
    let ancestry = match ancestry {
        Ok(out) if out.code == 0 => return Ok(ReconcileOutcome::AlreadyPublished { live_oid }),
        Ok(out) if out.code == 1 && out.stderr.is_empty() && fetch_failure.is_none() => {
            match require_full_history(&live_oid) {
                Ok(()) => return Ok(ReconcileOutcome::Moved { live_oid }),
                Err(reason) => reason,
            }
        }
        Ok(out) => format!(
            "git merge-base --is-ancestor exited {}: {}",
            out.code, out.stderr
        ),
        Err(err) => format!("git merge-base --is-ancestor failed: {err}"),
    };
    Err(ReconcileError::UnknownAncestry {
        live_oid,
        ancestry,
        fetch_failure,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = "1234567890abcdef1234567890abcdef12345678";

    #[test]
    fn wait_with_stdin_preserves_child_output_and_status() {
        let child = Command::new("sh")
            .args(["-c", "cat; printf 'diagnostic\\n' >&2; exit 7"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = wait_with_stdin(child, Some(b"input\n"), "write", "wait").unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stdout.as_slice(), b"input\n");
        assert_eq!(output.stderr.as_slice(), b"diagnostic\n");
    }

    fn git_exit(code: i32, stderr: &str) -> Result<GitOut, String> {
        Ok(GitOut {
            code,
            stdout: Vec::new(),
            stderr: stderr.to_owned(),
            timed_out: false,
        })
    }

    #[test]
    fn remote_reconcile_settles_on_git_ancestry_statuses() {
        let live_oid = LIVE.to_owned();
        let prove = |status| {
            classify_remote_ancestry(
                live_oid.clone(),
                git_exit(0, ""),
                git_exit(status, ""),
                |oid| {
                    assert_eq!(status, 1, "only negative ancestry needs the history check");
                    assert_eq!(oid, LIVE);
                    Ok(())
                },
            )
            .unwrap()
        };
        assert_eq!(
            prove(0),
            ReconcileOutcome::AlreadyPublished {
                live_oid: live_oid.clone()
            }
        );
        assert_eq!(prove(1), ReconcileOutcome::Moved { live_oid });
    }

    #[test]
    fn remote_reconcile_leaves_unreadable_ancestry_pending() {
        for (ancestry, reason) in [
            (
                git_exit(128, "unreadable commit"),
                "exited 128: unreadable commit",
            ),
            (
                Err("could not run Git".to_owned()),
                "failed: could not run Git",
            ),
            (git_exit(1, "read error"), "exited 1: read error"),
        ] {
            let error =
                classify_remote_ancestry(LIVE.to_owned(), git_exit(0, ""), ancestry, |_| {
                    panic!("unreadable ancestry does not settle the intent")
                })
                .unwrap_err();
            assert!(matches!(
                &error,
                ReconcileError::UnknownAncestry { live_oid, fetch_failure: None, .. }
                    if live_oid == LIVE
            ));
            assert!(String::from(error).contains(reason));
        }
    }

    #[test]
    fn remote_reconcile_after_fetch_failure_requires_positive_proof() {
        let live_oid = LIVE.to_owned();
        let reconcile = |status| {
            classify_remote_ancestry(
                live_oid.clone(),
                git_exit(128, "fetch unavailable"),
                git_exit(status, ""),
                |_| panic!("failed fetch cannot settle a negative"),
            )
        };
        assert_eq!(
            reconcile(0).unwrap(),
            ReconcileOutcome::AlreadyPublished {
                live_oid: live_oid.clone()
            }
        );
        for status in [1, 128] {
            let error = reconcile(status).unwrap_err();
            assert!(matches!(&error, ReconcileError::UnknownAncestry { .. }));
            let message = String::from(error);
            assert!(message.contains("git fetch exited 128"));
            assert!(!message.contains("fetch unavailable"));
            assert!(message.contains(&format!("git merge-base --is-ancestor exited {status}")));
        }
    }

    #[test]
    fn reconcile_negative_requires_complete_git_history() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("land-reconcile-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let scratch = Scratch(root);
        let origin = scratch.0.join("origin");
        let full = scratch.0.join("full");
        let shallow = scratch.0.join("shallow");
        let url = format!("file://{}", origin.display());
        let main = "refs/heads/main";
        let git_ok = |repo: &Path, args: &[&str]| {
            let out = run_git(repo, args, None).unwrap();
            assert_eq!(out.code, 0, "git {args:?}: {}", out.stderr);
        };
        let commit = |repo: &Path, message: &str| {
            git_ok(
                repo,
                &[
                    "-c",
                    "user.name=land-test",
                    "-c",
                    "user.email=land-test@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-qm",
                    message,
                ],
            );
            rev_parse_verify(repo, "HEAD").unwrap()
        };
        git_ok(&scratch.0, &["init", "-q", "-b", "main", "origin"]);
        let base = commit(&origin, "base");
        let composed = commit(&origin, "composed");
        git_ok(&scratch.0, &["clone", "-q", &url, "full"]);
        let live_oid = commit(&origin, "live");
        git_ok(&scratch.0, &["clone", "-q", "--depth=1", &url, "shallow"]);
        let unpublished = commit(&full, "unpublished in full");
        // Canonical advanced before recovery; publication is still proven by
        // the fetched history, never by the checkout's divergent HEAD.
        assert!(verify_accepted(Path::new(&url), &full, main, &base, &composed).is_err());
        assert_eq!(
            reconcile_post_crash_with_work(Path::new(&url), Some(&full), main, &base, &composed)
                .unwrap(),
            ReconcileOutcome::AlreadyPublished {
                live_oid: live_oid.clone()
            }
        );
        let refs = run_git(&full, &["for-each-ref", "refs/land-reconcile/"], None).unwrap();
        assert_eq!(refs.code, 0);
        assert!(refs.stdout.is_empty());
        let shallow_unpublished = commit(&shallow, "unpublished in shallow");

        assert!(require_readable_live_history(&origin, &unpublished)
            .unwrap_err()
            .contains("git rev-list could not read history"));
        assert_eq!(
            reconcile_post_crash(&origin, main, &base, &unpublished).unwrap(),
            ReconcileOutcome::Moved {
                live_oid: live_oid.clone()
            }
        );
        assert_eq!(
            reconcile_post_crash(&shallow, main, &base, &live_oid).unwrap(),
            ReconcileOutcome::AlreadyPublished {
                live_oid: shallow_unpublished.clone()
            }
        );
        assert!(reconcile_post_crash(&shallow, main, &base, &unpublished)
            .unwrap_err()
            .contains("history is shallow"));
        let tree_oid = rev_parse_verify(&origin, "HEAD^{tree}").unwrap();
        assert!(reconcile_post_crash(&origin, main, &base, &tree_oid)
            .unwrap_err()
            .contains("cat-file did not verify commit or absence"));
        assert_eq!(
            reconcile_post_crash_with_work(Path::new(&url), Some(&full), main, &base, &unpublished)
                .unwrap(),
            ReconcileOutcome::Moved { live_oid }
        );
        assert!(matches!(
            reconcile_post_crash_with_work(
                Path::new(&url), Some(&shallow), main, &base, &shallow_unpublished
            ),
            Err(ReconcileError::UnknownAncestry { ancestry, .. }) if ancestry.contains("history is shallow")
        ));
    }

    #[cfg(target_os = "linux")]
    fn thread_unreaped_children() -> Vec<(u32, char)> {
        let raw = std::fs::read_to_string("/proc/thread-self/children").unwrap_or_default();
        raw.split_whitespace()
            .filter_map(|tok| tok.parse::<u32>().ok())
            .filter_map(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let after = stat.rsplit_once(')')?.1.trim_start();
                Some((pid, after.chars().next()?))
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_run_git_reaps_child_on_stdin_broken_pipe() {
        let before: HashSet<u32> = thread_unreaped_children().into_iter().map(|(p, _)| p).collect();
        let payload = vec![b'x'; 1024 * 1024];
        let res = run_git(&std::env::temp_dir(), &["--version"], Some(&payload));
        assert!(res.is_err(), "expected broken-pipe error from run_git");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let leaked: Vec<(u32, char)> = thread_unreaped_children()
            .into_iter()
            .filter(|(p, _)| !before.contains(p))
            .collect();
        assert!(
            leaked.is_empty(),
            "run_git leaked unreaped child/zombie after stdin write error: {leaked:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_commit_tree_reaps_child_on_stdin_broken_pipe() {
        let before: HashSet<u32> = thread_unreaped_children().into_iter().map(|(p, _)| p).collect();
        let missing = std::env::temp_dir().join(format!("fleet-audit13-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let msg = "m".repeat(1024 * 1024);
        let res = commit_tree(
            &missing,
            "0000000000000000000000000000000000000000",
            &[],
            &msg,
        );
        assert!(res.is_err(), "expected commit_tree error, got {res:?}");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let leaked: Vec<(u32, char)> = thread_unreaped_children()
            .into_iter()
            .filter(|(p, _)| !before.contains(p))
            .collect();
        assert!(
            leaked.is_empty(),
            "commit_tree leaked unreaped child/zombie after stdin write error: {leaked:?}"
        );
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn valid_target_ref_rejects_refspec_colon_and_traversal() {
        assert!(valid_target_ref("refs/heads/main"));
        for bad in [
            "refs/heads/other:refs/heads/injected",
            "refs/heads/../../HEAD",
            "refs/",
            "refs/heads/main@{0}",
            "refs/heads/*",
        ] {
            assert!(
                !valid_target_ref(bad),
                "valid_target_ref accepted unsafe ref {bad:?}"
            );
        }
    }
}
