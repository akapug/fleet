//! Manual scratch-only rehearsal for the batched train engine (`fleetd land-door train`, Duty-4 M2).
//!
//! M2 is strictly a manual scratch-only rehearsal — NOT an isolated live shadow:
//! - Run only against a disposable clone + copied queue/journal with a trusted `--gate-cmd`
//!   running without live write authority (`--gate-cmd` runs via `sh -c` with the caller's
//!   inherited authority before receipt-shape checking).
//! - No live `--apply` (`--apply` and `TrainConfig { apply: true, .. }` fail closed with
//!   [`TrainError::ShadowOnlyApplyDisabled`] before touching any repo, ref, queue, mailbox, or
//!   journal), no resident wiring, and no proof from caller JSON.
//! - Live ref publishing, `results/<ticket>` mailbox answers, independent signed Judge receipt
//!   issuance, and exclusive live queue/ref custody stay disabled until M3.
//!
//! Reuses `door::{driver,state,journal,plan}` to read-only reconcile any unsettled `PublishIntent`
//! fail-closed before composing, validate and order queued tickets, compose up to `K` tickets with
//! sibling-conflict deferral, gate composed batches in one call with `(base, commit, tree)`
//! verdict caching and `O(log K)` binary-split bisection on red, and report the dry-run outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use fleetd_infra::crypto::sha256;
use fleetd_infra::fs::read_regular;
use serde_json::{json, Value};

use crate::{
    qualify, ArtifactTree, AttestationError, Candidate, GitOid, InputCone, Profile, ReceiptClaims,
    ReceiptVerifier, RunResult, Scope,
};

use super::driver::{compose_merge_commit, reconcile_post_crash_with_work, ReconcileOutcome};
use super::journal::{parse_jsonl, DoorEvent, PublishOutcome};
use super::plan::{bisect_split, BisectSplit, DoorSettings};
use super::state::{DoorState, PublishReconciliation};

const DEFAULT_MAX_BATCH: usize = 4;
const MAX_BATCH_UPPER: usize = 16;
const DEFAULT_TARGET_REF: &str = "refs/heads/main";
const DEFAULT_SELECTION_ID: &str = "train-gate";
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainTicket {
    pub ticket_id: String,
    pub tip: String,
    pub is_p0: bool,
    pub enqueued_ns: u128,
    pub dest: Option<String>,
    pub task_row: Option<String>,
    /// The paths the ticket declared at intake, read from the ticket's own record — what the never-ship
    /// check measures, never re-derived from a tip or a title.
    pub touched_paths: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainConfig {
    pub work_repo: PathBuf,
    pub dest_repo: PathBuf,
    pub target_ref: String,
    pub dest_filter: Option<String>,
    pub queue_dir: Option<PathBuf>,
    pub explicit_tickets: Vec<TrainTicket>,
    pub journal: PathBuf,
    pub settings_path: Option<PathBuf>,
    pub max_batch: usize,
    pub apply: bool,
    pub now_s: u64,
    pub selection_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainCandidate {
    pub compose_id: String,
    pub ticket_ids: Vec<String>,
    pub tips: Vec<String>,
    pub base_commit: String,
    pub composed_commit: String,
    pub composed_tree: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrainError {
    ShadowOnlyApplyDisabled(String),
    UnsupportedRemoteCas(String),
    LiveQueueRefused(String),
}

impl TrainError {
    pub fn shadow_only_apply_disabled() -> Self {
        Self::ShadowOnlyApplyDisabled(
            "M2 land-door train is a manual scratch-only rehearsal (not an isolated live shadow): no live --apply, no resident wiring, no proof from caller JSON; run only on a disposable clone + copied queue/journal with a trusted --gate-cmd running without live write authority (executed via `sh -c` with inherited authority before receipt-shape checking) until M3 wires independent signed receipt issuance and exclusive live queue/ref custody".to_owned(),
        )
    }
}

impl fmt::Display for TrainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShadowOnlyApplyDisabled(msg) => {
                write!(f, "shadow_only_apply_disabled: {msg}")
            }
            Self::UnsupportedRemoteCas(msg) => write!(f, "unsupported_remote_cas: {msg}"),
            Self::LiveQueueRefused(msg) => write!(f, "live_queue_refused: {msg}"),
        }
    }
}

impl std::error::Error for TrainError {}

/// Fail closed whenever `--apply` / `apply: true` is requested on the M2 shadow-only surface.
pub fn validate_shadow_only_mode(apply: bool) -> Result<(), TrainError> {
    if apply {
        return Err(TrainError::shadow_only_apply_disabled());
    }
    Ok(())
}

/// Structured, scope-bound gate verdict envelope checked for shape and candidate scope binding in
/// M2 shadow/dry-run mode. Independent cryptographic receipt issuance is wired in M3 before
/// `--apply` can be enabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GateReceipt {
    pub receipt_id: String,
    pub base_commit: String,
    pub composed_commit: String,
    pub composed_tree: String,
    pub selection_id: String,
}

impl GateReceipt {
    pub fn verify_for(
        &self,
        cand: &TrainCandidate,
        expected_selection_id: &str,
    ) -> Result<String, String> {
        if !is_valid_receipt_id(&self.receipt_id) {
            return Err(format!("invalid gate receipt_id: {:?}", self.receipt_id));
        }
        let expected_scope = train_scope(
            &cand.base_commit,
            &cand.composed_commit,
            &cand.composed_tree,
            expected_selection_id,
        )?;
        let envelope = serde_json::to_vec(&json!({
            "receipt_id": self.receipt_id,
            "verdict": "passed",
            "base_commit": self.base_commit,
            "composed_commit": self.composed_commit,
            "composed_tree": self.composed_tree,
            "selection_id": self.selection_id,
        }))
        .map_err(|e| format!("failed encoding receipt envelope: {e}"))?;
        let verifier = TrainReceiptVerifier;
        qualify(&expected_scope, Some(&envelope), &verifier)
            .map_err(|r| format!("gate receipt verification failed: {r:?}"))?;
        Ok(self.receipt_id.clone())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GateVerdict {
    Green { receipt: GateReceipt },
    Red { detail: String },
    InfraError { detail: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TicketOutcome {
    Pushed {
        ticket_id: String,
        tip: String,
        landed_commit: String,
    },
    DryRunGreen {
        ticket_id: String,
        tip: String,
        composed_commit: String,
        receipt: String,
    },
    AlreadyLanded {
        ticket_id: String,
        tip: String,
        base_oid: String,
    },
    Conflict {
        ticket_id: String,
        tip: String,
        reason: String,
    },
    Invalid {
        ticket_id: String,
        tip: String,
        reason: String,
    },
    Red {
        ticket_id: String,
        tip: String,
        detail: String,
    },
    Unjudged {
        ticket_id: String,
        tip: String,
        reason: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReconcileNote {
    AlreadyPublished {
        compose_id: String,
        live_oid: String,
        settled_events: usize,
    },
    CasMoved {
        compose_id: String,
        live_oid: String,
    },
    PendingSafeToRetry {
        compose_id: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrainOutcome {
    Complete,
    BaseMoved {
        expected_base: String,
        observed_base: String,
    },
    InfraError {
        detail: String,
    },
    Halted {
        reason: String,
    },
    PublishFailed {
        reason: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainReport {
    pub apply: bool,
    pub initial_base: String,
    pub final_base: String,
    pub gate_calls: usize,
    pub push_count: usize,
    pub reconciliation: Option<ReconcileNote>,
    pub outcome: TrainOutcome,
    pub ticket_outcomes: Vec<TicketOutcome>,
}

struct GitOut {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn usage_err(msg: impl Into<String>) -> (i32, String) {
    (2, msg.into())
}

fn runtime_err(msg: impl Into<String>) -> (i32, String) {
    (1, msg.into())
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_valid_ticket_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    if id.contains("..") {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_sha1_40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
}

fn valid_target_ref(r: &str) -> bool {
    r.starts_with("refs/")
        && !r.starts_with('-')
        && !r
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn is_valid_receipt_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && !id
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn train_scope(
    base_commit: &str,
    composed_commit: &str,
    composed_tree: &str,
    selection_id: &str,
) -> Result<Scope, String> {
    let base_oid = GitOid::from_hex(base_commit)
        .ok_or_else(|| format!("invalid base_commit OID: {base_commit:?}"))?;
    let commit_oid = GitOid::from_hex(composed_commit)
        .ok_or_else(|| format!("invalid composed_commit OID: {composed_commit:?}"))?;
    let tree_oid = GitOid::from_hex(composed_tree)
        .ok_or_else(|| format!("invalid composed_tree OID: {composed_tree:?}"))?;
    let candidate = Candidate::new(
        format!("land-door-train:{selection_id}:{}", base_oid.to_hex()),
        commit_oid,
    )
    .ok_or_else(|| "invalid train candidate scope".to_owned())?;
    let input_cone = InputCone(sha256(&[
        b"fleetd-gates:land-door-train:input-cone:v1\0",
        base_commit.as_bytes(),
        b"\0",
        composed_tree.as_bytes(),
    ]));
    let profile = Profile(sha256(&[
        b"fleetd-gates:land-door-train:selection:v1\0",
        selection_id.as_bytes(),
    ]));
    Ok(Scope {
        candidate,
        artifact: ArtifactTree(tree_oid),
        input_cone,
        profile,
    })
}

struct TrainReceiptVerifier;

impl ReceiptVerifier for TrainReceiptVerifier {
    fn verify(&self, envelope: &[u8]) -> Result<ReceiptClaims, AttestationError> {
        let doc: Value = serde_json::from_slice(envelope).map_err(|_| AttestationError::Unproved)?;
        let obj = doc.as_object().ok_or(AttestationError::Unproved)?;
        let receipt_id = obj
            .get("receipt_id")
            .and_then(Value::as_str)
            .ok_or(AttestationError::Unproved)?;
        if !is_valid_receipt_id(receipt_id) {
            return Err(AttestationError::Unproved);
        }
        let base_commit = obj
            .get("base_commit")
            .and_then(Value::as_str)
            .ok_or(AttestationError::Unproved)?;
        let composed_commit = obj
            .get("composed_commit")
            .and_then(Value::as_str)
            .ok_or(AttestationError::Unproved)?;
        let composed_tree = obj
            .get("composed_tree")
            .and_then(Value::as_str)
            .ok_or(AttestationError::Unproved)?;
        let selection_id = obj
            .get("selection_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or(AttestationError::Unproved)?;
        let verdict = obj
            .get("verdict")
            .and_then(Value::as_str)
            .ok_or(AttestationError::Unproved)?;
        let scope = train_scope(base_commit, composed_commit, composed_tree, selection_id)
            .map_err(|_| AttestationError::Unproved)?;
        let result = match verdict {
            "passed" | "green" => RunResult::Passed,
            "failed" | "red" => RunResult::Failed,
            _ => RunResult::Unknown,
        };
        Ok(ReceiptClaims { scope, result })
    }
}

fn is_https_remote(p: &Path) -> bool {
    p.to_str()
        .is_some_and(|s| s.starts_with("https://") || s.starts_with("http://"))
}

fn is_remote_url(p: &Path) -> bool {
    let Some(s) = p.to_str() else {
        return false;
    };
    if s.starts_with("https://")
        || s.starts_with("http://")
        || s.starts_with("ssh://")
        || s.starts_with("git://")
        || s.starts_with("file://")
    {
        return true;
    }
    // SCP-style remote URLs (e.g. git@example.invalid:org/repo.git) when not an existing local path.
    if !p.exists() {
        if let Some(colon) = s.find(':') {
            let host_part = &s[..colon];
            if !host_part.is_empty() && !host_part.contains('/') && host_part.contains('@') {
                return true;
            }
        }
    }
    false
}

/// Fail closed when `--apply` targets a non-local remote URL that lacks door-side expected-old CAS.
pub fn validate_apply_destination(dest_repo: &Path, apply: bool) -> Result<(), TrainError> {
    if apply && is_remote_url(dest_repo) {
        return Err(TrainError::UnsupportedRemoteCas(format!(
            "HTTPS/remote --apply requires door-side CAS; use --dry-run or a local/door bare repo until remote CAS is wired (dest={})",
            dest_repo.display()
        )));
    }
    Ok(())
}

fn run_git(repo: &Path, args: &[&str], keep_https_env: bool) -> Result<GitOut, String> {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .arg("-C")
        .arg(repo)
        .args(args);
    if !keep_https_env {
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    for name in SELECTION_ENV {
        cmd.env_remove(name);
    }
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed spawning git {:?}: {e}", args))?;
    Ok(GitOut {
        code: out.status.code().unwrap_or(-1),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    })
}

fn is_local_git_repo(p: &Path) -> bool {
    p.exists()
        && run_git(p, &["rev-parse", "--git-dir"], false)
            .map(|o| o.code == 0)
            .unwrap_or(false)
}

fn valid_remote_dest(p: &Path) -> Result<&str, String> {
    let s = p
        .to_str()
        .ok_or_else(|| "destination path is not valid UTF-8".to_owned())?;
    if s.is_empty() || s.starts_with('-') || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("invalid destination: {s:?}"));
    }
    Ok(s)
}

fn read_live_target_oid(
    dest_repo: &Path,
    work_repo: &Path,
    target_ref: &str,
) -> Result<String, String> {
    if !valid_target_ref(target_ref) {
        return Err(format!("invalid target_ref: {target_ref:?}"));
    }
    if is_local_git_repo(dest_repo) {
        let out = run_git(
            dest_repo,
            &["rev-parse", "--verify", "--quiet", &format!("{target_ref}^{{commit}}")],
            false,
        )?;
        if out.code != 0 {
            return Err(format!(
                "failed reading {target_ref} on {}: {}",
                dest_repo.display(),
                out.stderr
            ));
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !is_sha1_40(&oid) {
            return Err(format!("destination {target_ref} returned non-sha1 oid {oid:?}"));
        }
        return Ok(oid);
    }
    let dest_str = valid_remote_dest(dest_repo)?;
    let out = run_git(
        work_repo,
        &["ls-remote", "--refs", "--end-of-options", dest_str, target_ref],
        is_https_remote(dest_repo),
    )?;
    if out.code != 0 {
        return Err(format!("git ls-remote failed: {}", out.stderr));
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((oid, refname)) = line.split_once('\t') {
            if refname.trim() == target_ref && is_sha1_40(oid.trim()) {
                return Ok(oid.trim().to_owned());
            }
        }
    }
    Err(format!("ref {target_ref} not found on destination"))
}

fn ensure_commit_in_work_repo(
    work_repo: &Path,
    dest_repo: &Path,
    target_ref: &str,
    oid: &str,
) -> Result<(), String> {
    let check = run_git(
        work_repo,
        &["cat-file", "-e", &format!("{oid}^{{commit}}")],
        false,
    )?;
    if check.code == 0 {
        return Ok(());
    }
    let dest_str = valid_remote_dest(dest_repo)?;
    let fetch = run_git(
        work_repo,
        &["fetch", "-q", "--no-tags", "--end-of-options", dest_str, target_ref],
        is_https_remote(dest_repo),
    )?;
    if fetch.code != 0 {
        return Err(format!(
            "failed fetching {target_ref} from {}: {}",
            dest_repo.display(),
            fetch.stderr
        ));
    }
    let recheck = run_git(
        work_repo,
        &["cat-file", "-e", &format!("{oid}^{{commit}}")],
        false,
    )?;
    if recheck.code != 0 {
        return Err(format!("base commit {oid} missing in work repo after fetch"));
    }
    Ok(())
}

fn commit_exists(repo: &Path, sha: &str) -> Result<bool, String> {
    let out = run_git(repo, &["cat-file", "-e", &format!("{sha}^{{commit}}")], false)?;
    Ok(out.code == 0)
}

fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let out = run_git(
        repo,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        false,
    )?;
    match out.code {
        0 => Ok(true),
        1 => Ok(false),
        code => Err(format!(
            "git merge-base --is-ancestor {ancestor} {descendant} exited {code}: {}",
            out.stderr
        )),
    }
}

fn read_optional_utf8(path: &Path) -> Result<Option<String>, String> {
    match read_regular(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("{} is not valid UTF-8: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("failed reading {}: {e}", path.display())),
    }
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let idx = match (line.find('='), line.find(char::is_whitespace)) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let (k, rest) = line.split_at(idx);
    Some((k.trim(), rest[1..].trim()))
}

fn load_queue_tickets(
    queue_dir: &Path,
    dest_filter: Option<&str>,
) -> Result<(Vec<TrainTicket>, Vec<TicketOutcome>), String> {
    let tickets_dir = queue_dir.join("tickets");
    let results_dir = queue_dir.join("results");
    match std::fs::symlink_metadata(&tickets_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "refusing symlink or non-directory tickets dir {}",
                tickets_dir.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => {
            return Err(format!(
                "failed inspecting tickets dir {}: {e}",
                tickets_dir.display()
            ));
        }
    }

    let mut names = Vec::new();
    for ent in std::fs::read_dir(&tickets_dir)
        .map_err(|e| format!("failed reading {}: {e}", tickets_dir.display()))?
    {
        let ent = ent.map_err(|e| format!("failed reading dir entry: {e}"))?;
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            names.push(name);
        }
    }
    names.sort();

    let mut tickets = Vec::new();
    let mut invalid = Vec::new();
    for ticket_id in names {
        if std::fs::symlink_metadata(results_dir.join(&ticket_id)).is_ok() {
            continue;
        }
        if !is_valid_ticket_id(&ticket_id) {
            invalid.push(TicketOutcome::Invalid {
                ticket_id,
                tip: String::new(),
                reason: "invalid_ticket_id".to_owned(),
            });
            continue;
        }
        let path = tickets_dir.join(&ticket_id);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("failed stat on ticket {}: {e}", path.display())),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!("refusing symlink or non-regular ticket {}", path.display()));
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let raw_bytes = read_regular(&path)
            .map_err(|e| format!("failed reading ticket {}: {e}", path.display()))?;
        let text = String::from_utf8(raw_bytes)
            .map_err(|e| format!("ticket {} is not valid UTF-8: {e}", path.display()))?;

        let (mut tip, mut is_p0, mut dest, mut enqueued_ns) = (String::new(), false, None, mtime_ns);
        let mut task_row: Option<String> = None;
        let mut touched_paths: Vec<String> = Vec::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some((k, v)) = split_kv(line) else {
                continue;
            };
            match k {
                "tip" => tip = v.to_owned(),
                "priority" => is_p0 = v.eq_ignore_ascii_case("p0"),
                "dest" if !v.is_empty() => dest = Some(v.to_owned()),
                "task_row" if !v.is_empty() => task_row = Some(v.to_owned()),
                "touched_paths" if !v.is_empty() => {
                    touched_paths = v.split(',').map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
                }
                "enqueued_ns" => {
                    if let Ok(n) = v.parse::<u128>() {
                        enqueued_ns = n;
                    }
                }
                _ => {}
            }
        }
        if let Some(want) = dest_filter {
            if dest.as_deref() != Some(want) {
                continue;
            }
        }
        tickets.push(TrainTicket {
            ticket_id,
            tip,
            is_p0,
            enqueued_ns,
            dest,
            task_row,
            touched_paths,
        });
    }
    Ok((tickets, invalid))
}

fn load_settings(explicit: Option<&Path>, now_s: u64) -> Result<DoorSettings, String> {
    if let Some(p) = explicit {
        if let Some(raw) = read_optional_utf8(p)? {
            return DoorSettings::from_settings_json_at(&raw, now_s as f64)
                .map_err(|e| format!("settings {}: {e}", p.display()));
        }
    }
    Ok(DoorSettings::default())
}

fn load_door_state(journal: &Path, settings: DoorSettings) -> Result<DoorState, String> {
    let Some(raw) = read_optional_utf8(journal)? else {
        return Ok(DoorState::new(settings));
    };
    let parsed = parse_jsonl(&raw).map_err(|e| format!("journal {}: {e}", journal.display()))?;
    Ok(DoorState::replay(settings, &parsed.events))
}

struct TrainRunner<'a, F> {
    cfg: &'a TrainConfig,
    gate_fn: F,
    live_base: String,
    gate_calls: usize,
    max_gate_calls: usize,
    compose_seq: usize,
    verdict_cache: BTreeMap<(String, String, String), GateVerdict>,
    outcomes: Vec<TicketOutcome>,
    stop: Option<TrainOutcome>,
    /// Tips that conflicted only with an unlanded sibling: retried once the batch that held it resolves.
    deferred: Vec<TrainTicket>,
}

enum MergeWork {
    Clean,
    Conflict,
}

/// Merge `tip` onto `base` alone with `git merge-tree --write-tree`: exit 0 is clean, exit 1 is
/// git's own conflict answer, anything else is no answer (an error, never a conflict).
fn merge_work(repo: &Path, base: &str, tip: &str) -> Result<MergeWork, String> {
    let out = run_git(
        repo,
        &["merge-tree", "--write-tree", "--no-messages", base, tip],
        false,
    )?;
    match out.code {
        0 => Ok(MergeWork::Clean),
        1 => Ok(MergeWork::Conflict),
        code => Err(format!("git merge-tree {base} {tip} exited {code}: {}", out.stderr)),
    }
}

enum SliceResult {
    AllLanded,
    Evicted { remaining: Vec<TrainTicket> },
    Stopped,
}

impl<'a, F> TrainRunner<'a, F>
where
    F: FnMut(&TrainCandidate) -> GateVerdict,
{
    fn compose_with_eviction(
        &mut self,
        tickets: &[TrainTicket],
    ) -> Result<Option<(Vec<TrainTicket>, String, String)>, String> {
        let mut accepted: Vec<TrainTicket> = Vec::with_capacity(tickets.len());
        let mut cur = self.live_base.clone();

        for t in tickets {
            match compose_merge_commit(&self.cfg.work_repo, &cur, &[&t.tip], "train-step") {
                Ok(step) => {
                    accepted.push(t.clone());
                    cur = step.commit;
                }
                Err(reason) => {
                    match merge_work(&self.cfg.work_repo, &self.live_base, &t.tip) {
                        Ok(MergeWork::Clean) if !accepted.is_empty() => {
                            self.deferred.push(t.clone());
                        }
                        Ok(MergeWork::Conflict) => {
                            self.outcomes.push(TicketOutcome::Conflict {
                                ticket_id: t.ticket_id.clone(),
                                tip: t.tip.clone(),
                                reason: reason.clone(),
                            });
                        }
                        Ok(MergeWork::Clean) => {
                            self.outcomes.push(TicketOutcome::Unjudged {
                                ticket_id: t.ticket_id.clone(),
                                tip: t.tip.clone(),
                                reason: format!("compose_failed_without_conflict: {reason}"),
                            });
                        }
                        Err(work_row_err) => {
                            self.outcomes.push(TicketOutcome::Unjudged {
                                ticket_id: t.ticket_id.clone(),
                                tip: t.tip.clone(),
                                reason: format!("conflict_unclassified: {work_row_err}; compose: {reason}"),
                            });
                        }
                    }
                }
            }
        }

        if accepted.is_empty() {
            return Ok(None);
        }
        let tips: Vec<&str> = accepted.iter().map(|t| t.tip.as_str()).collect();
        let ids: Vec<&str> = accepted.iter().map(|t| t.ticket_id.as_str()).collect();
        let msg = format!("land-door train: {}", ids.join(", "));
        let composed = compose_merge_commit(&self.cfg.work_repo, &self.live_base, &tips, &msg)?;
        Ok(Some((accepted, composed.commit, composed.tree)))
    }

    fn record_unjudged(&mut self, tickets: &[TrainTicket], reason: &str) {
        for t in tickets {
            self.outcomes.push(TicketOutcome::Unjudged {
                ticket_id: t.ticket_id.clone(),
                tip: t.tip.clone(),
                reason: reason.to_owned(),
            });
        }
    }

    /// Record a shadow/dry-run green batch in memory only — zero ref writes, zero journal writes,
    /// zero mailbox `results/` writes.
    fn record_shadow_green_batch(
        &mut self,
        tickets: &[TrainTicket],
        candidate: &TrainCandidate,
        receipt: &GateReceipt,
    ) -> bool {
        let verified_receipt_id = match receipt.verify_for(candidate, &self.cfg.selection_id) {
            Ok(id) => id,
            Err(detail) => {
                self.record_unjudged(tickets, &format!("unverified_receipt: {detail}"));
                self.stop = Some(TrainOutcome::InfraError { detail });
                return false;
            }
        };

        for t in tickets {
            self.outcomes.push(TicketOutcome::DryRunGreen {
                ticket_id: t.ticket_id.clone(),
                tip: t.tip.clone(),
                composed_commit: candidate.composed_commit.clone(),
                receipt: verified_receipt_id.clone(),
            });
        }
        self.live_base = candidate.composed_commit.clone();
        true
    }

    fn process_slice(&mut self, slice: &[TrainTicket]) -> Result<SliceResult, String> {
        let Some((composed_tickets, composed_commit, composed_tree)) =
            self.compose_with_eviction(slice)?
        else {
            if self.stop.is_some() {
                return Ok(SliceResult::Stopped);
            }
            return Ok(SliceResult::AllLanded);
        };

        self.compose_seq += 1;
        let candidate = TrainCandidate {
            compose_id: format!("train-{}-{}", self.cfg.now_s, self.compose_seq),
            ticket_ids: composed_tickets.iter().map(|t| t.ticket_id.clone()).collect(),
            tips: composed_tickets.iter().map(|t| t.tip.clone()).collect(),
            base_commit: self.live_base.clone(),
            composed_commit,
            composed_tree: composed_tree.clone(),
        };

        let cache_key = (
            candidate.base_commit.clone(),
            candidate.composed_commit.clone(),
            candidate.composed_tree.clone(),
        );
        let verdict = if let Some(cached) = self.verdict_cache.get(&cache_key) {
            cached.clone()
        } else {
            if self.gate_calls >= self.max_gate_calls {
                self.record_unjudged(&composed_tickets, "gate_call_cap_reached");
                self.stop = Some(TrainOutcome::InfraError {
                    detail: format!("gate call safety cap ({}) reached", self.max_gate_calls),
                });
                return Ok(SliceResult::Stopped);
            }
            self.gate_calls += 1;
            let raw_verdict = (self.gate_fn)(&candidate);
            let checked = match raw_verdict {
                GateVerdict::Green { receipt } => {
                    match receipt.verify_for(&candidate, &self.cfg.selection_id) {
                        Ok(_) => GateVerdict::Green { receipt },
                        Err(detail) => GateVerdict::InfraError { detail },
                    }
                }
                other => other,
            };
            if !matches!(checked, GateVerdict::InfraError { .. }) {
                self.verdict_cache.insert(cache_key, checked.clone());
            }
            checked
        };

        match verdict {
            GateVerdict::Green { receipt } => {
                if self.record_shadow_green_batch(&composed_tickets, &candidate, &receipt) {
                    Ok(SliceResult::AllLanded)
                } else {
                    Ok(SliceResult::Stopped)
                }
            }
            GateVerdict::InfraError { detail } => {
                self.record_unjudged(&composed_tickets, &format!("infra_error: {detail}"));
                self.stop = Some(TrainOutcome::InfraError { detail });
                Ok(SliceResult::Stopped)
            }
            GateVerdict::Red { detail } => {
                if composed_tickets.len() == 1 {
                    let bad = &composed_tickets[0];
                    self.outcomes.push(TicketOutcome::Red {
                        ticket_id: bad.ticket_id.clone(),
                        tip: bad.tip.clone(),
                        detail,
                    });
                    return Ok(SliceResult::Evicted {
                        remaining: Vec::new(),
                    });
                }

                let ids: Vec<String> = composed_tickets
                    .iter()
                    .map(|t| t.ticket_id.clone())
                    .collect();
                let (left_ids, right_ids) = match bisect_split(&ids, &[]) {
                    BisectSplit::BinarySplit { left, right } => (left, right),
                    _ => {
                        let mid = ids.len() / 2;
                        (ids[..mid].to_vec(), ids[mid..].to_vec())
                    }
                };
                let by_id: BTreeMap<&str, TrainTicket> = composed_tickets
                    .iter()
                    .map(|t| (t.ticket_id.as_str(), t.clone()))
                    .collect();
                let left: Vec<TrainTicket> = left_ids
                    .iter()
                    .filter_map(|id| by_id.get(id.as_str()).cloned())
                    .collect();
                let right: Vec<TrainTicket> = right_ids
                    .iter()
                    .filter_map(|id| by_id.get(id.as_str()).cloned())
                    .collect();

                match self.process_slice(&left)? {
                    SliceResult::Stopped => {
                        self.record_unjudged(&right, "stopped_before_slice");
                        Ok(SliceResult::Stopped)
                    }
                    SliceResult::Evicted { mut remaining } => {
                        remaining.extend(right);
                        Ok(SliceResult::Evicted { remaining })
                    }
                    SliceResult::AllLanded => self.process_slice(&right),
                }
            }
        }
    }
}

/// Run one shadow/dry-run batched train pass against `cfg` using `gate_fn` to judge each composed
/// candidate. Fails closed with [`TrainError::ShadowOnlyApplyDisabled`] if `cfg.apply` is `true`
/// before touching any repo, ref, queue, mailbox, journal, or gate.
pub fn run_train<F>(cfg: &TrainConfig, gate_fn: F) -> Result<TrainReport, String>
where
    F: FnMut(&TrainCandidate) -> GateVerdict,
{
    validate_shadow_only_mode(cfg.apply).map_err(|e| e.to_string())?;
    if cfg.max_batch == 0 || cfg.max_batch > MAX_BATCH_UPPER {
        return Err(format!(
            "max_batch must be in 1..={MAX_BATCH_UPPER}, got {}",
            cfg.max_batch
        ));
    }
    if !valid_target_ref(&cfg.target_ref) {
        return Err(format!("invalid target_ref: {:?}", cfg.target_ref));
    }
    validate_apply_destination(&cfg.dest_repo, false).map_err(|e| e.to_string())?;

    let settings = load_settings(cfg.settings_path.as_deref(), cfg.now_s)?;
    let mut state = load_door_state(&cfg.journal, settings)?;

    // Step 1: Read-only pre-flight crash reconciliation (strictly fail-closed before compose/gate).
    let mut reconciliation = None;
    if let Some(intent) = state.pending_publish_intent.clone() {
        let outcome = reconcile_post_crash_with_work(
            &cfg.dest_repo,
            Some(&cfg.work_repo),
            &cfg.target_ref,
            &intent.expected_base,
            &intent.composed_commit,
        )
        .map_err(|e| format!("pre-flight reconciliation failed closed: {e}"))?;

        match outcome {
            ReconcileOutcome::AlreadyPublished { live_oid } => {
                let events = match state.reconcile_publish_intent(&live_oid, true, cfg.now_s) {
                    Some(PublishReconciliation::AlreadyPublished { events }) => events,
                    _ => Vec::new(),
                };
                for ev in &events {
                    state.apply(ev);
                }
                reconciliation = Some(ReconcileNote::AlreadyPublished {
                    compose_id: intent.compose_id,
                    live_oid,
                    settled_events: events.len(),
                });
            }
            ReconcileOutcome::Moved { live_oid } => {
                let events = match state.reconcile_publish_intent(&live_oid, false, cfg.now_s) {
                    Some(PublishReconciliation::CasMoved { events }) => events,
                    _ => Vec::new(),
                };
                for ev in &events {
                    state.apply(ev);
                }
                reconciliation = Some(ReconcileNote::CasMoved {
                    compose_id: intent.compose_id,
                    live_oid,
                });
            }
            ReconcileOutcome::PendingSafeToRetry => {
                let ev = DoorEvent::PublishAttempted {
                    compose_id: intent.compose_id.clone(),
                    result: PublishOutcome::Failed {
                        reason: "interrupted_before_publish_safe_to_retry".to_owned(),
                    },
                    at: cfg.now_s,
                };
                state.apply(&ev);
                reconciliation = Some(ReconcileNote::PendingSafeToRetry {
                    compose_id: intent.compose_id,
                });
            }
        }
    }

    if let Some(reason) = state.settings.halted_reason.clone() {
        return Ok(TrainReport {
            apply: false,
            initial_base: String::new(),
            final_base: String::new(),
            gate_calls: 0,
            push_count: 0,
            reconciliation,
            outcome: TrainOutcome::Halted { reason },
            ticket_outcomes: Vec::new(),
        });
    }

    let initial_base = read_live_target_oid(&cfg.dest_repo, &cfg.work_repo, &cfg.target_ref)?;
    ensure_commit_in_work_repo(
        &cfg.work_repo,
        &cfg.dest_repo,
        &cfg.target_ref,
        &initial_base,
    )?;

    // Step 2: Strict ticket admission, deduplication, ordering, and already-landed skipping.
    let mut raw_tickets = Vec::new();
    let mut outcomes = Vec::new();
    if let Some(qdir) = cfg.queue_dir.as_deref() {
        let (loaded, invalid) = load_queue_tickets(qdir, cfg.dest_filter.as_deref())?;
        raw_tickets.extend(loaded);
        outcomes.extend(invalid);
    }
    for t in &cfg.explicit_tickets {
        if let Some(want) = cfg.dest_filter.as_deref() {
            if t.dest.as_deref() != Some(want) {
                continue;
            }
        }
        raw_tickets.push(t.clone());
    }

    // The measurement is scoped to what the codex names: a ticket BOUND to a row that reads as a work row, whose
    // intent is read from the task record. A ticket bound to no row is not this check's subject (it is an
    // ordinary tip the door's own rules measure), and a work tree holding no manifest is not one either —
    // this is the shadow-only M2 surface, whose rehearsal tree is a scratch clone with no export manifest.
    // Refusing on those would break contracts this criterion does not touch.
    let manifest_text = match super::never_ship::manifest_in(&cfg.work_repo) {
        Ok(Some(text)) => Some(text),
        Ok(None) => None,
        Err(e) => {
            for t in raw_tickets.iter().filter(|t| t.task_row.is_some()) {
                outcomes.push(TicketOutcome::Invalid {
                    ticket_id: t.ticket_id.clone(),
                    tip: t.tip.clone(),
                    reason: format!("never_ship: cannot read the export manifest: {e}"),
                });
            }
            raw_tickets.retain(|t| t.task_row.is_none());
            None
        }
    };
    if let Some(manifest_text) = manifest_text {
        for t in raw_tickets.iter().filter(|t| t.task_row.is_some()) {
            // The ticket's row's own intent, read from the task record. A record that cannot be read is
            // UNKNOWN and refuses this ticket: the error is carried into its answer, never swallowed into
            // a clearance, and never turned into a failure of the whole train.
            let row_intent = match super::never_ship::row_intent_result(t.task_row.as_deref()) {
                Ok(i) => i,
                Err(e) => {
                    outcomes.push(TicketOutcome::Invalid {
                        ticket_id: t.ticket_id.clone(),
                        tip: t.tip.clone(),
                        reason: format!("never_ship: {e}"),
                    });
                    continue;
                }
            };
            let event = DoorEvent::TicketSubmitted {
                ticket_id: t.ticket_id.clone(),
                tip: t.tip.clone(),
                priority: if t.is_p0 { "p0".to_owned() } else { "normal".to_owned() },
                queued_at: 0,
                touched_paths: t.touched_paths.clone(),
                touches_manifest_pin: false,
                caller_declared_irreversible: false,
                agreement: None,
                builder_gate: None,
            };
            if let Err(refusals) = super::never_ship::check(
                Some(manifest_text.as_str()),
                t.task_row.as_deref(),
                row_intent.as_deref(),
                &event,
            ) {
                outcomes.push(TicketOutcome::Invalid {
                    ticket_id: t.ticket_id.clone(),
                    tip: t.tip.clone(),
                    reason: format!("never_ship: {}", super::never_ship::words(&refusals)),
                });
            }
        }
    }
    // The refused-ID exclusion runs ONCE, outside both manifest branches: a ticket answered Invalid must not
    // be admitted under another of its copies (a rowless duplicate with the same id), whichever branch refused
    // it. The ID is excluded, not the ticket object, so every copy of it leaves together.
    let refused: BTreeSet<String> = outcomes
        .iter()
        .filter_map(|o| match o {
            TicketOutcome::Invalid { ticket_id, reason, .. } if reason.starts_with("never_ship:") => {
                Some(ticket_id.clone())
            }
            _ => None,
        })
        .collect();
    raw_tickets.retain(|t| !refused.contains(&t.ticket_id));

    raw_tickets.sort_by(|a, b| {
        (!a.is_p0)
            .cmp(&!b.is_p0)
            .then_with(|| a.enqueued_ns.cmp(&b.enqueued_ns))
            .then_with(|| a.ticket_id.cmp(&b.ticket_id))
    });

    let mut seen_ids = BTreeSet::new();
    let mut batch = Vec::new();
    for t in raw_tickets {
        if batch.len() >= cfg.max_batch {
            break;
        }
        if !seen_ids.insert(t.ticket_id.clone()) {
            continue;
        }
        if !is_valid_ticket_id(&t.ticket_id) {
            outcomes.push(TicketOutcome::Invalid {
                ticket_id: t.ticket_id,
                tip: t.tip,
                reason: "invalid_ticket_id".to_owned(),
            });
            continue;
        }
        if !is_sha1_40(&t.tip) {
            outcomes.push(TicketOutcome::Invalid {
                ticket_id: t.ticket_id,
                tip: t.tip,
                reason: "invalid_tip_sha".to_owned(),
            });
            continue;
        }
        if !commit_exists(&cfg.work_repo, &t.tip)? {
            outcomes.push(TicketOutcome::Invalid {
                ticket_id: t.ticket_id,
                tip: t.tip,
                reason: "missing_commit_object".to_owned(),
            });
            continue;
        }
        if is_ancestor(&cfg.work_repo, &t.tip, &initial_base)? {
            outcomes.push(TicketOutcome::AlreadyLanded {
                ticket_id: t.ticket_id.clone(),
                tip: t.tip.clone(),
                base_oid: initial_base.clone(),
            });
            continue;
        }
        if batch.len() < cfg.max_batch {
            batch.push(t);
        }
    }

    if batch.is_empty() {
        return Ok(TrainReport {
            apply: false,
            initial_base: initial_base.clone(),
            final_base: initial_base,
            gate_calls: 0,
            push_count: 0,
            reconciliation,
            outcome: TrainOutcome::Complete,
            ticket_outcomes: outcomes,
        });
    }

    // Step 3: Shadow/dry-run compose, gate, and bisect on red (zero ref/journal/mailbox writes).
    let max_gate_calls = batch.len().saturating_mul(2).max(1);
    let mut runner = TrainRunner {
        cfg,
        gate_fn,
        live_base: initial_base.clone(),
        gate_calls: 0,
        max_gate_calls,
        compose_seq: 0,
        verdict_cache: BTreeMap::new(),
        outcomes,
        stop: None,
        deferred: Vec::new(),
    };

    // Each round resolves at least one ticket (the first tip of every compose is merged onto the
    // shadow base itself, so it is never deferred) or stops, so rounds are bounded by the batch.
    let mut pending = batch;
    for _round in 0..=cfg.max_batch {
        while !pending.is_empty() {
            match runner.process_slice(&pending)? {
                SliceResult::AllLanded | SliceResult::Stopped => break,
                SliceResult::Evicted { remaining } => pending = remaining,
            }
        }
        if runner.stop.is_some() || runner.deferred.is_empty() {
            break;
        }
        pending = std::mem::take(&mut runner.deferred);
    }
    let left = std::mem::take(&mut runner.deferred);
    runner.record_unjudged(&left, "deferred_sibling_conflict_unresolved");

    Ok(TrainReport {
        apply: false,
        initial_base,
        final_base: runner.live_base,
        gate_calls: runner.gate_calls,
        push_count: 0,
        reconciliation,
        outcome: runner.stop.unwrap_or(TrainOutcome::Complete),
        ticket_outcomes: runner.outcomes,
    })
}

fn parse_gate_cmd_json(stdout: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(stdout) {
        if v.is_object() {
            return Some(v);
        }
    }
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if v.is_object() {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn extract_bound_receipt_from_json(
    doc: &Value,
    expected_verdicts: &[&str],
) -> Result<(GateReceipt, Option<String>), String> {
    let obj = doc
        .as_object()
        .ok_or_else(|| "gate receipt JSON is not an object".to_owned())?;
    let verdict = obj
        .get("verdict")
        .and_then(Value::as_str)
        .ok_or_else(|| "gate receipt missing string 'verdict'".to_owned())?;
    if !expected_verdicts.contains(&verdict) {
        return Err(format!(
            "gate receipt verdict {verdict:?} not in {:?}",
            expected_verdicts
        ));
    }
    let req = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("gate receipt missing string '{k}'"))
    };
    let receipt = GateReceipt {
        receipt_id: req("receipt_id")?,
        base_commit: req("base_commit")?,
        composed_commit: req("composed_commit")?,
        composed_tree: req("composed_tree")?,
        selection_id: req("selection_id")?,
    };
    let detail = obj
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((receipt, detail))
}

fn run_gate_shell_cmd(
    work_repo: &Path,
    gate_cmd: &str,
    selection_id: &str,
    cand: &TrainCandidate,
) -> GateVerdict {
    let output = Command::new("sh")
        .arg("-c")
        .arg(gate_cmd)
        .current_dir(work_repo)
        .env("FLEET_TRAIN_REPO", work_repo)
        .env("FLEET_TRAIN_BASE", &cand.base_commit)
        .env("FLEET_TRAIN_COMMIT", &cand.composed_commit)
        .env("FLEET_TRAIN_TREE", &cand.composed_tree)
        .env("FLEET_TRAIN_COMPOSE_ID", &cand.compose_id)
        .env("FLEET_TRAIN_SELECTION_ID", selection_id)
        .env("FLEET_TRAIN_TICKETS", cand.ticket_ids.join(","))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    let out = match output {
        Ok(o) => o,
        Err(e) => {
            return GateVerdict::InfraError {
                detail: format!("failed spawning gate-cmd: {e}"),
            };
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if stdout.contains("NOT CHECKED")
        || stderr.contains("NOT CHECKED")
        || stdout.contains("SELECT_JOB_UNANSWERED")
        || stderr.contains("SELECT_JOB_UNANSWERED")
    {
        return GateVerdict::InfraError {
            detail: "gate output contained unanswered marker".to_owned(),
        };
    }
    match out.status.code() {
        Some(0) => {
            let Some(doc) = parse_gate_cmd_json(&stdout) else {
                return GateVerdict::InfraError {
                    detail: "unverified exit-0 gate output: missing structured JSON receipt"
                        .to_owned(),
                };
            };
            let (receipt, _) = match extract_bound_receipt_from_json(&doc, &["passed", "green"]) {
                Ok(pair) => pair,
                Err(e) => {
                    return GateVerdict::InfraError {
                        detail: format!("unverified exit-0 gate receipt: {e}"),
                    };
                }
            };
            if let Err(e) = receipt.verify_for(cand, selection_id) {
                return GateVerdict::InfraError {
                    detail: format!("unverified exit-0 gate receipt: {e}"),
                };
            }
            GateVerdict::Green { receipt }
        }
        Some(1) => {
            let Some(doc) = parse_gate_cmd_json(&stdout) else {
                return GateVerdict::InfraError {
                    detail: format!(
                        "unverified exit-1 gate output without structured red receipt: {stderr}"
                    ),
                };
            };
            let (receipt, detail_opt) =
                match extract_bound_receipt_from_json(&doc, &["failed", "red"]) {
                    Ok(pair) => pair,
                    Err(e) => {
                        return GateVerdict::InfraError {
                            detail: format!("unverified exit-1 gate receipt: {e}"),
                        };
                    }
                };
            if let Err(e) = receipt.verify_for(cand, selection_id) {
                return GateVerdict::InfraError {
                    detail: format!("unverified exit-1 gate receipt: {e}"),
                };
            }
            let detail = detail_opt
                .or_else(|| (!stderr.is_empty()).then_some(stderr))
                .unwrap_or_else(|| format!("verified red receipt {}", receipt.receipt_id));
            GateVerdict::Red { detail }
        }
        Some(17) => GateVerdict::InfraError {
            detail: format!("gate-cmd exited 17 (infra/regen refusal): {stderr}"),
        },
        Some(code) => GateVerdict::InfraError {
            detail: format!("gate-cmd exited {code}: {stderr}"),
        },
        None => GateVerdict::InfraError {
            detail: "gate-cmd terminated by signal".to_owned(),
        },
    }
}

fn parse_explicit_ticket(spec: &str, idx: usize) -> Result<TrainTicket, (i32, String)> {
    let (id, rest) = spec.split_once('=').ok_or_else(|| {
        usage_err(format!(
            "train: --ticket must be <id>=<40hex>[:p0|:normal], got {spec:?}"
        ))
    })?;
    let (tip, is_p0) = match rest.split_once(':') {
        Some((t, prio)) if prio.eq_ignore_ascii_case("p0") => (t, true),
        Some((t, prio)) if prio.eq_ignore_ascii_case("normal") => (t, false),
        Some((_, prio)) => {
            return Err(usage_err(format!(
                "train: --ticket priority must be p0 or normal, got {prio:?}"
            )));
        }
        None => (rest, false),
    };
    Ok(TrainTicket {
        ticket_id: id.to_owned(),
        tip: tip.to_owned(),
        is_p0,
        enqueued_ns: idx as u128,
        dest: None,
        task_row: None,
        touched_paths: Vec::new(),
    })
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, (i32, String)> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| usage_err(format!("train: missing value for {flag}")))
}

fn report_to_json(report: &TrainReport) -> Value {
    let reconciliation = report.reconciliation.as_ref().map(|r| match r {
        ReconcileNote::AlreadyPublished {
            compose_id,
            live_oid,
            settled_events,
        } => json!({
            "status": "already_published",
            "compose_id": compose_id,
            "live_oid": live_oid,
            "settled_events": settled_events,
        }),
        ReconcileNote::CasMoved {
            compose_id,
            live_oid,
        } => json!({
            "status": "cas_moved",
            "compose_id": compose_id,
            "live_oid": live_oid,
        }),
        ReconcileNote::PendingSafeToRetry { compose_id } => json!({
            "status": "pending_safe_to_retry",
            "compose_id": compose_id,
        }),
    });
    let outcome = match &report.outcome {
        TrainOutcome::Complete => json!({"status": "complete"}),
        TrainOutcome::BaseMoved {
            expected_base,
            observed_base,
        } => json!({
            "status": "base_moved",
            "expected_base": expected_base,
            "observed_base": observed_base,
        }),
        TrainOutcome::InfraError { detail } => json!({
            "status": "infra_error",
            "detail": detail,
        }),
        TrainOutcome::Halted { reason } => json!({
            "status": "halted",
            "reason": reason,
        }),
        TrainOutcome::PublishFailed { reason } => json!({
            "status": "publish_failed",
            "reason": reason,
        }),
    };
    let tickets: Vec<Value> = report
        .ticket_outcomes
        .iter()
        .map(|o| match o {
            TicketOutcome::Pushed {
                ticket_id,
                tip,
                landed_commit,
            } => json!({
                "status": "pushed",
                "ticket_id": ticket_id,
                "tip": tip,
                "landed_commit": landed_commit,
            }),
            TicketOutcome::DryRunGreen {
                ticket_id,
                tip,
                composed_commit,
                receipt,
            } => json!({
                "status": "dry_run_green",
                "ticket_id": ticket_id,
                "tip": tip,
                "composed_commit": composed_commit,
                "receipt": receipt,
            }),
            TicketOutcome::AlreadyLanded {
                ticket_id,
                tip,
                base_oid,
            } => json!({
                "status": "already_landed",
                "ticket_id": ticket_id,
                "tip": tip,
                "base_oid": base_oid,
            }),
            TicketOutcome::Conflict {
                ticket_id,
                tip,
                reason,
            } => json!({
                "status": "conflict",
                "ticket_id": ticket_id,
                "tip": tip,
                "reason": reason,
            }),
            TicketOutcome::Invalid {
                ticket_id,
                tip,
                reason,
            } => json!({
                "status": "invalid",
                "ticket_id": ticket_id,
                "tip": tip,
                "reason": reason,
            }),
            TicketOutcome::Red {
                ticket_id,
                tip,
                detail,
            } => json!({
                "status": "red",
                "ticket_id": ticket_id,
                "tip": tip,
                "detail": detail,
            }),
            TicketOutcome::Unjudged {
                ticket_id,
                tip,
                reason,
            } => json!({
                "status": "unjudged",
                "ticket_id": ticket_id,
                "tip": tip,
                "reason": reason,
            }),
        })
        .collect();
    json!({
        "apply": report.apply,
        "initial_base": report.initial_base,
        "final_base": report.final_base,
        "gate_calls": report.gate_calls,
        "push_count": report.push_count,
        "reconciliation": reconciliation,
        "outcome": outcome,
        "tickets": tickets,
    })
}

const TRAIN_CLI_USAGE: &str = "\
usage: fleetd land-door train [options] --dest-repo PATH --journal PATH --gate-cmd CMD (--queue-dir DIR | --ticket ID=SHA[:p0|:normal])...
Manual scratch-only rehearsal for the batched train engine (Duty-4 M2) — NOT an isolated live shadow.

SCRATCH-ONLY REHEARSAL LIMITS (M2):
  - Scope: run manually ONLY against a disposable clone + copied queue/journal.
  - Gate trust boundary: --gate-cmd executes via `sh -c` with the caller's inherited authority BEFORE receipt-shape checking;
    supply only a trusted --gate-cmd running without live write authority.
  - No live --apply: fails closed (zero ref writes, zero journal mutations, zero mailbox results/ writes).
  - No resident wiring: manual invocation only; not wired into any resident daemon/keeper loop.
  - No proof from caller JSON: receipt JSON is checked for shape and candidate scope binding only, NOT an independent proof
    (independent signed receipt issuance and exclusive live queue/ref custody are deferred to M3).

options:
  --work-repo, --repo PATH   disposable local work clone for merge composition (default: .)
  --dest-repo PATH           disposable destination clone to read target ref from (read-only in M2)
  --target-ref REF           target git ref (default: refs/heads/main)
  --dest NAME                optional destination filter for queue/explicit tickets
  --queue-dir DIR            copied queue directory to read pending tickets from (read-only)
  --ticket ID=SHA[:prio]     explicit ticket entry (repeatable; prio: p0|normal)
  --journal PATH             copied door event journal path (read-only in M2)
  --settings PATH            optional DoorSettings JSON path
  --max-batch N              max tickets per batch (1..=16, default: 4)
  --gate-cmd CMD             trusted gate command (runs via `sh -c` with inherited authority, no live write authority) returning a JSON verdict
  --selection-id ID          selection id bound into gate receipts (default: train-gate)
  --dry-run                  explicit scratch-only dry-run mode (the only mode enabled in M2)
  --now UNIX_S               override timestamp in seconds
  -h, --help                 print this usage text";

/// CLI entrypoint for `fleetd land-door train` (M2 shadow/dry-run only).
pub fn cli_run(args: &[String], stdout: &mut dyn Write) -> Result<i32, (i32, String)> {
    let mut work_repo = PathBuf::from(".");
    let mut dest_repo: Option<PathBuf> = None;
    let mut target_ref = DEFAULT_TARGET_REF.to_owned();
    let mut dest_filter: Option<String> = None;
    let mut queue_dir: Option<PathBuf> = None;
    let mut explicit_tickets = Vec::new();
    let mut journal: Option<PathBuf> = None;
    let mut settings_path: Option<PathBuf> = None;
    let mut max_batch = DEFAULT_MAX_BATCH;
    let mut gate_cmd: Option<String> = None;
    let mut saw_help = false;
    let mut now_s = now_unix_s();
    let mut selection_id = DEFAULT_SELECTION_ID.to_owned();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => saw_help = true,
            "--apply" => {
                return Err(usage_err(
                    TrainError::shadow_only_apply_disabled().to_string(),
                ));
            }
            s if s.starts_with("--apply=") => {
                return Err(usage_err(
                    TrainError::shadow_only_apply_disabled().to_string(),
                ));
            }
            "--repo" | "--work-repo" => {
                work_repo = PathBuf::from(next_val(args, &mut i, "--work-repo")?);
            }
            "--dest-repo" => {
                dest_repo = Some(PathBuf::from(next_val(args, &mut i, "--dest-repo")?));
            }
            "--target-ref" => {
                target_ref = next_val(args, &mut i, "--target-ref")?.to_owned();
            }
            "--dest" => {
                dest_filter = Some(next_val(args, &mut i, "--dest")?.to_owned());
            }
            "--queue-dir" => {
                queue_dir = Some(PathBuf::from(next_val(args, &mut i, "--queue-dir")?));
            }
            "--ticket" => {
                let raw = next_val(args, &mut i, "--ticket")?;
                explicit_tickets.push(parse_explicit_ticket(raw, explicit_tickets.len())?);
            }
            "--journal" => {
                journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?));
            }
            "--settings" => {
                settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?));
            }
            "--max-batch" => {
                let raw = next_val(args, &mut i, "--max-batch")?;
                max_batch = raw.parse::<usize>().map_err(|_| {
                    usage_err(format!("train: invalid --max-batch {raw:?}"))
                })?;
            }
            "--gate-cmd" => {
                gate_cmd = Some(next_val(args, &mut i, "--gate-cmd")?.to_owned());
            }
            "--dry-run" => {}
            "--selection-id" => {
                selection_id = next_val(args, &mut i, "--selection-id")?.to_owned();
            }
            "--now" => {
                let raw = next_val(args, &mut i, "--now")?;
                now_s = raw
                    .parse::<u64>()
                    .map_err(|_| usage_err(format!("train: invalid --now {raw:?}")))?;
            }
            other => return Err(usage_err(format!("train: unknown arg {other:?}"))),
        }
        i += 1;
    }

    if saw_help {
        writeln!(stdout, "{TRAIN_CLI_USAGE}")
            .map_err(|e| runtime_err(format!("stdout write failed: {e}")))?;
        return Ok(0);
    }

    let dest_repo = dest_repo.ok_or_else(|| usage_err("train: --dest-repo is required"))?;
    let journal = journal.ok_or_else(|| usage_err("train: --journal is required"))?;
    let gate_cmd = gate_cmd.ok_or_else(|| usage_err("train: --gate-cmd is required"))?;
    if queue_dir.is_none() && explicit_tickets.is_empty() {
        return Err(usage_err("train: --queue-dir or --ticket is required"));
    }

    let cfg = TrainConfig {
        work_repo: work_repo.clone(),
        dest_repo,
        target_ref,
        dest_filter,
        queue_dir,
        explicit_tickets,
        journal,
        settings_path,
        max_batch,
        apply: false,
        now_s,
        selection_id,
    };

    let selection_for_cmd = cfg.selection_id.clone();
    let report = run_train(&cfg, |cand| {
        run_gate_shell_cmd(&work_repo, &gate_cmd, &selection_for_cmd, cand)
    })
    .map_err(runtime_err)?;

    let encoded = serde_json::to_string(&report_to_json(&report))
        .map_err(|e| runtime_err(format!("json encode failed: {e}")))?;
    writeln!(stdout, "{encoded}")
        .map_err(|e| runtime_err(format!("stdout write failed: {e}")))?;

    Ok(match report.outcome {
        TrainOutcome::Complete => 0,
        TrainOutcome::BaseMoved { .. } => 4,
        TrainOutcome::InfraError { .. }
        | TrainOutcome::Halted { .. }
        | TrainOutcome::PublishFailed { .. } => 1,
    })
}
