#![forbid(unsafe_code)]
//! Production Duty 4 land/gate coordinator connecting `judge::GateEvaluator::evaluate_snapshot`,
//! `GitRepoSnapshotSource`, `ManagedProcessRunner`, `CheckCatalog`, `queue::Queue`, and
//! atomic CAS `git update-ref` on the server-owned destination repository.

pub use crate::bridge_receipts::{
    PersistedCheckSummary, PersistedTransitionReceipt, TransitionKey, TransitionPhase,
};
use crate::bridge_receipts::{load_receipts, save_receipts};
use crate::judge::{
    issue_signed_envelope, CheckCatalog, CheckId, GateAdmission, GateCheckSpec, GateConfig,
    GateDecision, GateEvaluator, GateRefusal, GateSnapshotSource, GitRepoSnapshotSource,
    ManagedProcessRunner, ReceiptEvidence, RepoId, RepoSnapshot,
};
use crate::queue::{Admission, Liveness, Observation, Queue, SubmitError, Terminal, Tip};
use fleetd_infra::crypto::{ed25519_public_key, hex_encode, random_bytes, valid_public_key};
use fleetd_infra::time::UtcTimestamp;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::Mutex;

pub const DEFAULT_TARGET_REF: &str = "refs/heads/main";
pub const SERVER_JUDGE_KEY_ID: &str = "local-judge";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorError {
    InvalidArgument(String),
    UnknownTrunk(String),
    UnapprovedCheck(String),
    UntrustedSigner(String),
    SignerNotFound(String),
    PrNotFound { trunk: String, pr_id: u64 },
    DeclarationVersionMismatch { expected: u64, actual: u64 },
    ScopeMismatch { expected: (String, String), actual: (String, String) },
    StaleBase { expected: String, actual: String },
    RefUpdateFailed(String),
    ReceiptStoreFailed(String),
    GateRefused(GateRefusal),
    QueueError(SubmitError),
    StatePoisoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueAdmissionState {
    Queued,
    Attached,
    Adopted,
    Settled,
}

impl QueueAdmissionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Attached => "attached",
            Self::Adopted => "adopted",
            Self::Settled => "settled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandReceipt {
    /// Detached Ed25519 receipt supplied by the caller and verified against a registered signer.
    Provided {
        key_id: String,
        envelope_bytes: Vec<u8>,
    },
    /// Server-side Judge execution for commandless `job.submit kind=LAND` (kept Go `fabc land`).
    ServerJudge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrunkDeclaration {
    pub trunk: String,
    pub project: String,
    pub repo: String,
    pub repo_id: RepoId,
    pub repo_path: PathBuf,
    pub target_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandProposalRequest {
    pub trunk: String,
    /// Optional optimistic base check; the server ALWAYS resolves the authoritative base from `target_ref`.
    pub expected_base_ref: Option<String>,
    /// Optional trunk declaration version captured at authorization time (refuses if redeclared mid-flight).
    pub expected_declaration_version: Option<u64>,
    /// Optional `(project, repo)` scope captured at authorization time (refuses if trunk scope changed).
    pub expected_scope: Option<(String, String)>,
    pub tip_ref: String,
    pub receipt: LandReceipt,
    pub now: UtcTimestamp,
    pub attempt: String,
    /// The attempt names one caller's one land (a submit's idempotency key): once landed it is answered from its receipt,
    /// wherever the trunk went since. Other attempts are names a caller may use again.
    pub attempt_lands_once: bool,
    /// Optional bare source repo (from `SourceStore`) to fetch `tip_ref` from if not yet in `repo_path`.
    pub source_bare_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrMergeRequest {
    pub trunk: String,
    pub pr_id: u64,
    pub expected_declaration_version: Option<u64>,
    pub expected_scope: Option<(String, String)>,
    pub key_id: String,
    pub envelope_bytes: Vec<u8>,
    pub now: UtcTimestamp,
    pub attempt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandProposalOutcome {
    pub admission: GateAdmission,
    pub target_ref: String,
    pub old_oid: String,
    pub new_oid: String,
    pub candidate_tree: String,
    pub declaration_version: u64,
    pub queue_state: QueueAdmissionState,
    pub position: usize,
    pub generation: u64,
    pub attempt: String,
    pub reconciled_retry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandLogEntry {
    pub seq: u64,
    pub trunk: String,
    pub target_ref: String,
    pub actor: String,
    pub base_ref: String,
    pub tip_ref: String,
    pub candidate_tree: Option<String>,
    pub declaration_version: u64,
    pub admitted: bool,
    pub decision_digest: Option<String>,
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandSlotSummary {
    pub tip: String,
    pub attempt: String,
    pub position: usize,
    pub generation: u64,
    pub terminal: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandStatusReport {
    pub trunk: String,
    pub project: String,
    pub repo: String,
    pub repo_id: String,
    pub repo_path: String,
    pub target_ref: String,
    pub declaration_version: u64,
    pub current_oid: Option<String>,
    pub approved_check_count: usize,
    pub check_count: usize,
    pub signer_count: usize,
    pub waiting_count: usize,
    pub total_slots: usize,
    pub slots: Vec<LandSlotSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectInspectReport {
    pub trunk: String,
    pub repo_id: String,
    pub target_ref: String,
    pub base: String,
    pub tip: String,
    pub tree: String,
    pub cone_sha256: String,
    pub changed_paths: Vec<String>,
    pub selected_checks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSummary {
    pub trunk: String,
    pub project: String,
    pub repo: String,
    pub repo_id: String,
    pub repo_path: String,
    pub target_ref: String,
    pub declaration_version: u64,
    pub approved_checks: Vec<String>,
    pub checks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModulesReport {
    pub modules: Vec<ModuleSummary>,
    pub active_signers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReview {
    pub reviewer: String,
    pub verdict: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestRecord {
    pub id: u64,
    pub trunk: String,
    pub author: String,
    pub title: String,
    pub base_ref: String,
    pub tip_ref: String,
    pub merged: bool,
    pub decision_digest: Option<String>,
    pub reviews: Vec<PrReview>,
}

struct TrunkState {
    trunk: String,
    project: String,
    repo: String,
    repo_id: RepoId,
    repo_path: PathBuf,
    target_ref: String,
    declaration_version: u64,
    approved_catalog: BTreeMap<CheckId, GateCheckSpec>,
    catalog: CheckCatalog,
    queue: Queue,
    prs: BTreeMap<u64, PullRequestRecord>,
    next_pr_id: u64,
}

struct CoordinatorState {
    trunks: BTreeMap<String, TrunkState>,
    signers: BTreeMap<String, [u8; 32]>,
    receipts: BTreeMap<TransitionKey, PersistedTransitionReceipt>,
    log: Vec<LandLogEntry>,
    next_log_seq: u64,
}

/// Production Duty 4 coordinator that owns trunk declarations, trusted Ed25519 signers,
/// server-approved `CheckCatalog`s, `queue::Queue`s, durable transition receipts, invokes
/// `GateEvaluator::evaluate_snapshot` with `GitRepoSnapshotSource` + `ManagedProcessRunner`,
/// and performs atomic CAS `git update-ref` on the server-owned destination repository.
pub struct GateLandCoordinator {
    evaluator: GateEvaluator,
    judge_signing_seed: [u8; 32],
    receipt_store_path: Option<PathBuf>,
    state: Mutex<CoordinatorState>,
    /// Transition lock held across BOTH trunk redeclaration/policy updates AND land
    /// qualification/CAS ref moves. Lock ordering is ALWAYS `land_lock` -> `state`.
    land_lock: Mutex<()>,
}

impl Default for GateLandCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl GateLandCoordinator {
    pub fn new() -> Self {
        Self::with_config(GateConfig::default())
    }

    pub fn with_config(config: GateConfig) -> Self {
        Self::build(config, None, BTreeMap::new())
    }

    pub fn with_receipt_store(
        config: GateConfig,
        receipt_store_path: PathBuf,
    ) -> Result<Self, CoordinatorError> {
        let receipts = load_receipts(&receipt_store_path)
            .map_err(CoordinatorError::ReceiptStoreFailed)?;
        Ok(Self::build(config, Some(receipt_store_path), receipts))
    }

    fn build(
        config: GateConfig,
        receipt_store_path: Option<PathBuf>,
        receipts: BTreeMap<TransitionKey, PersistedTransitionReceipt>,
    ) -> Self {
        let judge_signing_seed: [u8; 32] = random_bytes().expect("os csprng");
        let mut signers = BTreeMap::new();
        signers.insert(SERVER_JUDGE_KEY_ID.to_owned(), ed25519_public_key(&judge_signing_seed));
        Self {
            evaluator: GateEvaluator::new(config),
            judge_signing_seed,
            receipt_store_path,
            state: Mutex::new(CoordinatorState {
                trunks: BTreeMap::new(),
                signers,
                receipts,
                log: Vec::new(),
                next_log_seq: 1,
            }),
            land_lock: Mutex::new(()),
        }
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, CoordinatorState>, CoordinatorError> {
        self.state.lock().map_err(|_| CoordinatorError::StatePoisoned)
    }

    fn lock_land(&self) -> Result<std::sync::MutexGuard<'_, ()>, CoordinatorError> {
        self.land_lock.lock().map_err(|_| CoordinatorError::StatePoisoned)
    }

    fn trunk_ref<'a>(guard: &'a CoordinatorState, trunk: &str) -> Result<&'a TrunkState, CoordinatorError> {
        guard.trunks.get(trunk).ok_or_else(|| CoordinatorError::UnknownTrunk(trunk.to_owned()))
    }

    fn trunk_mut<'a>(guard: &'a mut CoordinatorState, trunk: &str) -> Result<&'a mut TrunkState, CoordinatorError> {
        guard.trunks.get_mut(trunk).ok_or_else(|| CoordinatorError::UnknownTrunk(trunk.to_owned()))
    }

    fn submit_queue_slot(
        queue: &mut Queue,
        tip_hex: &str,
        attempt: String,
    ) -> Result<(crate::queue::Ownership, usize, u64, String), CoordinatorError> {
        let tip = Tip::from_str(tip_hex)
            .map_err(|_| CoordinatorError::InvalidArgument(format!("invalid tip oid: {tip_hex}")))?;
        let incumbent = dead_incumbent(queue, &tip);
        let submit = queue
            .submit(tip, attempt, observed_dead(incumbent.as_ref()))
            .map_err(CoordinatorError::QueueError)?;
        let slot = match submit {
            Admission::Queued(s) | Admission::Attached(s) | Admission::Adopted(s) | Admission::Settled(s) => s,
        };
        Ok((slot.owner().clone(), slot.position(), slot.owner().generation(), slot.owner().attempt().to_owned()))
    }

    fn persist_receipts(
        &self,
        receipts: &BTreeMap<TransitionKey, PersistedTransitionReceipt>,
    ) -> Result<(), CoordinatorError> {
        if let Some(path) = &self.receipt_store_path {
            save_receipts(path, receipts).map_err(CoordinatorError::ReceiptStoreFailed)?;
        }
        Ok(())
    }

    /// Declare or redeclare a trunk under the transition lock, returning the monotonic
    /// `declaration_version` assigned to this declaration.
    pub fn declare_trunk(&self, decl: TrunkDeclaration) -> Result<u64, CoordinatorError> {
        let name = decl.trunk.trim();
        if name.is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "trunk name must be non-empty".to_owned(),
            ));
        }
        if decl.project.trim().is_empty() || decl.repo.trim().is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "project and repo must be non-empty".to_owned(),
            ));
        }
        if !valid_target_ref(&decl.target_ref) {
            return Err(CoordinatorError::InvalidArgument(format!(
                "invalid target_ref '{}': must be a full refs/... ref",
                decl.target_ref
            )));
        }
        if !decl.repo_path.is_dir() {
            return Err(CoordinatorError::InvalidArgument(format!(
                "repo_path is not a directory: {}",
                decl.repo_path.display()
            )));
        }
        let _land_guard = self.lock_land()?;
        let mut guard = self.lock_state()?;
        let destination = format!("{}:{}", decl.repo_id.as_str(), decl.target_ref);
        let version = match guard.trunks.get_mut(name) {
            Some(existing) => {
                existing.project = decl.project;
                existing.repo = decl.repo;
                existing.repo_id = decl.repo_id;
                existing.repo_path = decl.repo_path;
                existing.target_ref = decl.target_ref;
                existing.declaration_version = existing.declaration_version.saturating_add(1);
                existing.declaration_version
            }
            None => {
                guard.trunks.insert(
                    name.to_owned(),
                    TrunkState {
                        trunk: name.to_owned(),
                        project: decl.project,
                        repo: decl.repo,
                        repo_id: decl.repo_id,
                        repo_path: decl.repo_path,
                        target_ref: decl.target_ref,
                        declaration_version: 1,
                        approved_catalog: BTreeMap::new(),
                        catalog: CheckCatalog::new(Vec::new()),
                        queue: Queue::new(destination),
                        prs: BTreeMap::new(),
                        next_pr_id: 1,
                    },
                );
                1
            }
        };
        Ok(version)
    }

    /// Server-owned `(project, repo)` scope for a declared trunk.
    pub fn trunk_scope(&self, trunk: &str) -> Result<(String, String), CoordinatorError> {
        let (p, r, _) = self.trunk_scope_binding(trunk)?;
        Ok((p, r))
    }

    /// Server-owned `(project, repo, declaration_version)` binding for a declared trunk.
    pub fn trunk_scope_binding(
        &self,
        trunk: &str,
    ) -> Result<(String, String, u64), CoordinatorError> {
        let guard = self.lock_state()?;
        let t = Self::trunk_ref(&guard, trunk)?;
        Ok((t.project.clone(), t.repo.clone(), t.declaration_version))
    }

    /// Find the declared `(trunk, declaration_version)` for `(project, repo)`.
    pub fn find_trunk_for_repo_binding(
        &self,
        project: &str,
        repo: &str,
    ) -> Result<Option<(String, u64)>, CoordinatorError> {
        let guard = self.lock_state()?;
        let found = guard
            .trunks
            .values()
            .find(|t| t.project == project && t.repo == repo)
            .map(|t| (t.trunk.clone(), t.declaration_version));
        Ok(found)
    }

    pub fn add_signer(
        &self,
        key_id: &str,
        verifying_key: [u8; 32],
    ) -> Result<(), CoordinatorError> {
        let key_id = key_id.trim();
        if key_id.is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "key_id must be non-empty".to_owned(),
            ));
        }
        if !valid_public_key(&verifying_key) {
            return Err(CoordinatorError::InvalidArgument(
                "verifying_key is not a valid Ed25519 public key".to_owned(),
            ));
        }
        let mut guard = self.lock_state()?;
        guard.signers.insert(key_id.to_owned(), verifying_key);
        Ok(())
    }

    pub fn revoke_signer(&self, key_id: &str) -> Result<(), CoordinatorError> {
        let mut guard = self.lock_state()?;
        guard
            .signers
            .remove(key_id)
            .ok_or_else(|| CoordinatorError::SignerNotFound(key_id.to_owned()))?;
        Ok(())
    }

    /// Admin-only server check catalog management: approves check definitions that
    /// `agreement.publish` may subsequently bind to a trunk.
    pub fn approve_check_catalog(
        &self,
        trunk: &str,
        checks: Vec<GateCheckSpec>,
        replace: bool,
    ) -> Result<usize, CoordinatorError> {
        if checks.is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "approved catalog checks must be non-empty".to_owned(),
            ));
        }
        let _land_guard = self.lock_land()?;
        let mut guard = self.lock_state()?;
        let entry = Self::trunk_mut(&mut guard, trunk)?;
        if replace {
            entry.approved_catalog.clear();
        }
        for spec in checks {
            entry.approved_catalog.insert(spec.id.clone(), spec);
        }
        Ok(entry.approved_catalog.len())
    }

    /// Publish an agreement for `trunk`, strictly bound to the separately admin-approved
    /// server check catalog. Any check missing from `approved_catalog` or differing in any
    /// field (command, args, kind, input_patterns, timeouts, tooth) is refused.
    pub fn publish_agreement(
        &self,
        trunk: &str,
        checks: Vec<GateCheckSpec>,
    ) -> Result<usize, CoordinatorError> {
        if checks.is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "agreement checks must be non-empty".to_owned(),
            ));
        }
        let _land_guard = self.lock_land()?;
        let mut guard = self.lock_state()?;
        let entry = Self::trunk_mut(&mut guard, trunk)?;
        let mut verified = Vec::with_capacity(checks.len());
        for spec in checks {
            let Some(approved) = entry.approved_catalog.get(&spec.id) else {
                return Err(CoordinatorError::UnapprovedCheck(format!(
                    "check '{}' is not in server-approved catalog for trunk '{trunk}'",
                    spec.id.as_str()
                )));
            };
            if approved != &spec {
                return Err(CoordinatorError::UnapprovedCheck(format!(
                    "check '{}' definition does not match server-approved catalog for trunk '{trunk}'",
                    spec.id.as_str()
                )));
            }
            verified.push(approved.clone());
        }
        let count = verified.len();
        entry.catalog = CheckCatalog::new(verified);
        Ok(count)
    }

    /// Publish an agreement for `trunk` by selecting check IDs strictly from the
    /// admin-approved server check catalog.
    pub fn publish_agreement_by_ids(
        &self,
        trunk: &str,
        check_ids: Vec<CheckId>,
    ) -> Result<usize, CoordinatorError> {
        if check_ids.is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "agreement check_ids must be non-empty".to_owned(),
            ));
        }
        let _land_guard = self.lock_land()?;
        let mut guard = self.lock_state()?;
        let entry = Self::trunk_mut(&mut guard, trunk)?;
        let mut verified = Vec::with_capacity(check_ids.len());
        for id in check_ids {
            let approved = entry.approved_catalog.get(&id).ok_or_else(|| {
                CoordinatorError::UnapprovedCheck(format!(
                    "check '{}' is not in server-approved catalog for trunk '{trunk}'",
                    id.as_str()
                ))
            })?;
            verified.push(approved.clone());
        }
        let count = verified.len();
        entry.catalog = CheckCatalog::new(verified);
        Ok(count)
    }

    /// Production snapshot-driven land evaluation and atomic CAS destination ref update.
    ///
    /// 1. Serializes with `declare_trunk` under `land_lock` and verifies `(scope, declaration_version)`.
    /// 2. Resolves authoritative destination base OID + candidate tip/tree OIDs; if the ref already
    ///    advanced to `candidate_tree` for a recorded transition tuple, reconciles `queue::Queue` and
    ///    the durable receipt store idempotently without double-recording.
    /// 3. Runs `GateEvaluator::evaluate_snapshot` with `GitRepoSnapshotSource` + `ManagedProcessRunner`.
    /// 4. Prepares the transition in `queue::Queue` + durable receipt store, executes atomic CAS
    ///    `git update-ref <target_ref> <tip> <old_oid>`, and settles `queue::Queue` (`Terminal::Landed`)
    ///    + durable receipt (`TransitionPhase::Landed`) BEFORE returning `Ok`.
    pub fn propose_land(
        &self,
        actor: &str,
        req: LandProposalRequest,
    ) -> Result<LandProposalOutcome, CoordinatorError> {
        if req.attempt.trim().is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "attempt identity must be non-empty".to_owned(),
            ));
        }
        let _land_guard = self.lock_land()?;

        let (repo_id, repo_path, target_ref, declaration_version, catalog, provided_vk) = {
            let guard = self.lock_state()?;
            let trunk_state = Self::trunk_ref(&guard, &req.trunk)?;
            if let Some(expected_ver) = req.expected_declaration_version {
                if trunk_state.declaration_version != expected_ver {
                    return Err(CoordinatorError::DeclarationVersionMismatch {
                        expected: expected_ver,
                        actual: trunk_state.declaration_version,
                    });
                }
            }
            if let Some((ref exp_proj, ref exp_repo)) = req.expected_scope {
                if trunk_state.project != *exp_proj || trunk_state.repo != *exp_repo {
                    return Err(CoordinatorError::ScopeMismatch {
                        expected: (exp_proj.clone(), exp_repo.clone()),
                        actual: (trunk_state.project.clone(), trunk_state.repo.clone()),
                    });
                }
            }
            let vk = match &req.receipt {
                LandReceipt::Provided { key_id, .. } => {
                    let key = guard
                        .signers
                        .get(key_id)
                        .copied()
                        .ok_or_else(|| CoordinatorError::UntrustedSigner(key_id.clone()))?;
                    Some((key_id.clone(), key))
                }
                LandReceipt::ServerJudge => None,
            };
            (
                trunk_state.repo_id.clone(),
                trunk_state.repo_path.clone(),
                trunk_state.target_ref.clone(),
                trunk_state.declaration_version,
                trunk_state.catalog.clone(),
                vk,
            )
        };

        // 1. Server-owned current destination OID from the actual target repo on disk.
        let dest_base_hex = resolve_commit_oid(&repo_path, &target_ref)?;

        // 2. Ensure candidate tip objects exist in destination repo (fetch from SourceStore bare repo if needed).
        if let Some(source_bare) = &req.source_bare_path {
            ensure_commit_present(&repo_path, source_bare, &req.tip_ref, self.evaluator.config())?;
        }

        let expected_base_oid = match &req.expected_base_ref {
            Some(expected_base) => Some(resolve_commit_oid(&repo_path, expected_base)?),
            None => None,
        };

        // 3. Idempotent retry reconciliation: if the destination ref ALREADY moved to this
        //    transition's candidate_tree, or past its tip, or this very attempt landed it once, reconcile queue +
        //    receipt store and return the SAME terminalized attempt/receipt without failing StaleBase, landing a
        //    second time or double-recording.
        if let Ok(tip_oid) = resolve_commit_oid(&repo_path, &req.tip_ref) {
            if let (Ok(tip_tree_oid), Ok(dest_tree_oid)) = (
                resolve_tree_oid(&repo_path, &tip_oid),
                resolve_tree_oid(&repo_path, &dest_base_hex),
            ) {
                let same_tree = dest_tree_oid == tip_tree_oid;
                let has_tip = same_tree || is_ancestor(&repo_path, &tip_oid, &dest_base_hex)?;
                let landed = |k: &TransitionKey, r: &PersistedTransitionReceipt| {
                    let this_land = req.attempt_lands_once && r.attempt == req.attempt && r.phase == TransitionPhase::Landed;
                    let in_trunk = (same_tree || (has_tip && r.tip_oid == tip_oid))
                        && expected_base_oid.as_ref().is_none_or(|exp| k.observed_base == *exp);
                    k.trunk == req.trunk && k.destination_ref == target_ref && k.candidate_tree == tip_tree_oid
                        && k.declaration_version == declaration_version && (in_trunk || (this_land && r.tip_oid == tip_oid))
                };
                if let Some(outcome) = self.reconcile_landed_retry(&req.trunk, landed)? {
                    return Ok(outcome);
                }
            }
        }

        if let Some(expected_oid) = expected_base_oid {
            if expected_oid != dest_base_hex {
                return Err(CoordinatorError::StaleBase {
                    expected: expected_oid,
                    actual: dest_base_hex,
                });
            }
        }

        let source = GitRepoSnapshotSource::new(repo_id.clone(), repo_path.clone());
        let runner = ManagedProcessRunner::new(repo_path.clone());

        // 4. Build or attach receipt and evaluate through `judge.rs`.
        let receipt = match req.receipt {
            LandReceipt::Provided {
                key_id,
                envelope_bytes,
            } => {
                let (_, trusted_verifying_key) = provided_vk
                    .ok_or_else(|| CoordinatorError::UntrustedSigner(key_id.clone()))?;
                ReceiptEvidence {
                    envelope_bytes,
                    expected_key_id: key_id,
                    trusted_verifying_key,
                }
            }
            LandReceipt::ServerJudge => {
                let snap = source
                    .resolve_snapshot(&dest_base_hex, &req.tip_ref)
                    .map_err(CoordinatorError::GateRefused)?;
                let checks = catalog.select_for_paths(&snap.cone.changed_paths);
                let cone = snap.cone.filter_for_checks(&checks);
                let check_ids: Vec<&str> = checks.iter().map(|c| c.id.as_str()).collect();
                let ts_ms = (req.now.as_unix_f64() * 1000.0) as i64;
                let env_bytes = issue_signed_envelope(
                    &self.judge_signing_seed,
                    SERVER_JUDGE_KEY_ID,
                    repo_id.as_str(),
                    &snap.tree.0.to_hex(),
                    &snap.tip.to_hex(),
                    &cone,
                    &check_ids,
                    ts_ms,
                )
                .map_err(CoordinatorError::GateRefused)?;
                ReceiptEvidence {
                    envelope_bytes: env_bytes,
                    expected_key_id: SERVER_JUDGE_KEY_ID.to_owned(),
                    trusted_verifying_key: ed25519_public_key(&self.judge_signing_seed),
                }
            }
        };

        let decision = self.evaluator.evaluate_snapshot(
            &source,
            &dest_base_hex,
            &req.tip_ref,
            &catalog,
            receipt,
            req.now,
            &runner,
        );

        match decision {
            GateDecision::Allow(admission) => {
                let tip_hex = admission.tip.to_hex();
                let candidate_tree = admission.tree.0.to_hex();
                let digest_hex = hex_encode(&admission.decision_digest);
                let transition_key = TransitionKey {
                    trunk: req.trunk.clone(),
                    destination_ref: target_ref.clone(),
                    observed_base: dest_base_hex.clone(),
                    candidate_tree: candidate_tree.clone(),
                    declaration_version,
                };

                // Re-verify observed base on disk right before prepare/CAS.
                let live_base = resolve_commit_oid(&repo_path, &target_ref)?;
                if live_base != dest_base_hex {
                    return Err(CoordinatorError::StaleBase {
                        expected: dest_base_hex,
                        actual: live_base,
                    });
                }

                // 5. Prepare queue slot + persist Prepared transition receipt BEFORE CAS.
                let (owner, position, generation, recorded_attempt) = {
                    let mut guard = self.lock_state()?;
                    let (owner, position, generation, recorded_attempt) = {
                        let trunk_state = Self::trunk_mut(&mut guard, &req.trunk)?;
                        if trunk_state.declaration_version != declaration_version {
                            return Err(CoordinatorError::DeclarationVersionMismatch {
                                expected: declaration_version,
                                actual: trunk_state.declaration_version,
                            });
                        }
                        Self::submit_queue_slot(&mut trunk_state.queue, &tip_hex, req.attempt.clone())?
                    };
                    let prepared = PersistedTransitionReceipt::from_admission(
                        transition_key.clone(),
                        &admission,
                        recorded_attempt.clone(),
                        position,
                        generation,
                        TransitionPhase::Prepared,
                    );
                    guard.receipts.insert(transition_key.clone(), prepared);
                    self.persist_receipts(&guard.receipts)?;
                    (owner, position, generation, recorded_attempt)
                };

                // 6. ACTUAL atomic CAS ref transition on the destination git repo!
                if let Err(cas_err) = cas_update_ref(&repo_path, &target_ref, &tip_hex, &dest_base_hex) {
                    let already_at_tree = resolve_commit_oid(&repo_path, &target_ref)
                        .and_then(|oid| resolve_tree_oid(&repo_path, &oid))
                        .map(|t| t == candidate_tree)
                        .unwrap_or(false);
                    if !already_at_tree {
                        let mut guard = self.lock_state()?;
                        if let Some(trunk_state) = guard.trunks.get_mut(&req.trunk) {
                            let _ = trunk_state.queue.finish(&owner, Terminal::Failed);
                        }
                        guard.receipts.remove(&transition_key);
                        let _ = self.persist_receipts(&guard.receipts);
                        return Err(cas_err);
                    }
                }

                // 7. Settle queue::Queue (Terminal::Landed) + persist Landed receipt BEFORE acknowledging Ok!
                {
                    let mut guard = self.lock_state()?;
                    if let Some(trunk_state) = guard.trunks.get_mut(&req.trunk) {
                        let _ = trunk_state.queue.finish(&owner, Terminal::Landed);
                    }
                    if let Some(rec) = guard.receipts.get_mut(&transition_key) {
                        rec.phase = TransitionPhase::Landed;
                    }
                    self.persist_receipts(&guard.receipts)?;
                    let seq = guard.next_log_seq;
                    guard.next_log_seq = seq.saturating_add(1);
                    guard.log.push(LandLogEntry {
                        seq,
                        trunk: req.trunk,
                        target_ref: target_ref.clone(),
                        actor: actor.to_owned(),
                        base_ref: dest_base_hex.clone(),
                        tip_ref: tip_hex.clone(),
                        candidate_tree: Some(candidate_tree.clone()),
                        declaration_version,
                        admitted: true,
                        decision_digest: Some(digest_hex),
                        refusal: None,
                    });
                }

                Ok(LandProposalOutcome {
                    admission,
                    target_ref,
                    old_oid: dest_base_hex,
                    new_oid: tip_hex,
                    candidate_tree,
                    declaration_version,
                    queue_state: QueueAdmissionState::Settled,
                    position,
                    generation,
                    attempt: recorded_attempt,
                    reconciled_retry: false,
                })
            }
            GateDecision::Refuse(refusal) => {
                let mut guard = self.lock_state()?;
                let seq = guard.next_log_seq;
                guard.next_log_seq = seq.saturating_add(1);
                guard.log.push(LandLogEntry {
                    seq,
                    trunk: req.trunk,
                    target_ref,
                    actor: actor.to_owned(),
                    base_ref: dest_base_hex,
                    tip_ref: req.tip_ref,
                    candidate_tree: None,
                    declaration_version,
                    admitted: false,
                    decision_digest: None,
                    refusal: Some(format!("{refusal:?}")),
                });
                Err(CoordinatorError::GateRefused(refusal))
            }
        }
    }

    fn reconcile_landed_retry(
        &self,
        trunk: &str,
        landed: impl Fn(&TransitionKey, &PersistedTransitionReceipt) -> bool,
    ) -> Result<Option<LandProposalOutcome>, CoordinatorError> {
        let mut guard = self.lock_state()?;
        let matched_key = guard.receipts.iter().find(|(k, r)| landed(k, r)).map(|(k, _)| k.clone());
        let Some(key) = matched_key else {
            return Ok(None);
        };
        let (tip_oid, attempt, was_prepared) = {
            let rec = guard
                .receipts
                .get_mut(&key)
                .ok_or(CoordinatorError::StatePoisoned)?;
            let was_prepared = rec.phase != TransitionPhase::Landed;
            rec.phase = TransitionPhase::Landed;
            (rec.tip_oid.clone(), rec.attempt.clone(), was_prepared)
        };
        let (position, generation, recorded_attempt) = {
            let trunk_state = Self::trunk_mut(&mut guard, trunk)?;
            let (owner, pos, gen, att) = Self::submit_queue_slot(&mut trunk_state.queue, &tip_oid, attempt.clone())?;
            let _ = trunk_state.queue.finish(&owner, Terminal::Landed);
            (pos, gen, att)
        };
        if let Some(rec) = guard.receipts.get_mut(&key) {
            rec.position = position;
            rec.generation = generation;
            rec.attempt = recorded_attempt.clone();
        }
        if was_prepared {
            self.persist_receipts(&guard.receipts)?;
        }
        let rec = guard
            .receipts
            .get(&key)
            .ok_or(CoordinatorError::StatePoisoned)?
            .clone();
        let admission = rec
            .to_gate_admission()
            .map_err(CoordinatorError::ReceiptStoreFailed)?;
        Ok(Some(LandProposalOutcome {
            admission,
            target_ref: rec.key.destination_ref,
            old_oid: rec.key.observed_base,
            new_oid: rec.tip_oid,
            candidate_tree: rec.key.candidate_tree,
            declaration_version: rec.key.declaration_version,
            queue_state: QueueAdmissionState::Settled,
            position: rec.position,
            generation: rec.generation,
            attempt: rec.attempt,
            reconciled_retry: true,
        }))
    }

    pub fn inspect_select(
        &self,
        trunk: &str,
        base_ref: Option<&str>,
        tip_ref: &str,
    ) -> Result<SelectInspectReport, CoordinatorError> {
        let (repo_id, repo_path, target_ref, catalog) = {
            let guard = self.lock_state()?;
            let t = Self::trunk_ref(&guard, trunk)?;
            (
                t.repo_id.clone(),
                t.repo_path.clone(),
                t.target_ref.clone(),
                t.catalog.clone(),
            )
        };
        let resolved_base = match base_ref {
            Some(b) if !b.trim().is_empty() => b.to_owned(),
            _ => resolve_commit_oid(&repo_path, &target_ref)?,
        };
        let source = GitRepoSnapshotSource::new(repo_id.clone(), repo_path);
        let snap = source
            .resolve_snapshot(&resolved_base, tip_ref)
            .map_err(CoordinatorError::GateRefused)?;
        let selected = catalog.select_for_paths(&snap.cone.changed_paths);
        let filtered_cone = snap.cone.filter_for_checks(&selected);
        Ok(SelectInspectReport {
            trunk: trunk.to_owned(),
            repo_id: repo_id.as_str().to_owned(),
            target_ref,
            base: snap.base.to_hex(),
            tip: snap.tip.to_hex(),
            tree: snap.tree.0.to_hex(),
            cone_sha256: filtered_cone.cone_sha256_hex(),
            changed_paths: snap
                .cone
                .changed_paths
                .iter()
                .map(|p| p.as_str().to_owned())
                .collect(),
            selected_checks: selected.iter().map(|c| c.id.as_str().to_owned()).collect(),
        })
    }

    pub fn preview_patch(
        &self,
        trunk: &str,
        base_ref: Option<&str>,
        tip_ref: &str,
    ) -> Result<RepoSnapshot, CoordinatorError> {
        let (repo_id, repo_path, target_ref) = {
            let guard = self.lock_state()?;
            let t = Self::trunk_ref(&guard, trunk)?;
            (t.repo_id.clone(), t.repo_path.clone(), t.target_ref.clone())
        };
        let resolved_base = match base_ref {
            Some(b) if !b.trim().is_empty() => b.to_owned(),
            _ => resolve_commit_oid(&repo_path, &target_ref)?,
        };
        let source = GitRepoSnapshotSource::new(repo_id, repo_path);
        source
            .resolve_snapshot(&resolved_base, tip_ref)
            .map_err(CoordinatorError::GateRefused)
    }

    pub fn land_status(&self, trunk: &str) -> Result<LandStatusReport, CoordinatorError> {
        let guard = self.lock_state()?;
        let t = Self::trunk_ref(&guard, trunk)?;
        let current_oid = resolve_commit_oid(&t.repo_path, &t.target_ref).ok();
        let slots: Vec<LandSlotSummary> = t
            .queue
            .slots()
            .map(|s| LandSlotSummary {
                tip: s.tip().as_str().to_owned(),
                attempt: s.owner().attempt().to_owned(),
                position: s.position(),
                generation: s.owner().generation(),
                terminal: s.terminal().map(|term| format!("{term:?}")),
            })
            .collect();
        let waiting_count = t.queue.waiting().count();
        Ok(LandStatusReport {
            trunk: t.trunk.clone(),
            project: t.project.clone(),
            repo: t.repo.clone(),
            repo_id: t.repo_id.as_str().to_owned(),
            repo_path: t.repo_path.to_string_lossy().into_owned(),
            target_ref: t.target_ref.clone(),
            declaration_version: t.declaration_version,
            current_oid,
            approved_check_count: t.approved_catalog.len(),
            check_count: t.catalog.checks().len(),
            signer_count: guard.signers.len(),
            waiting_count,
            total_slots: slots.len(),
            slots,
        })
    }

    pub fn land_log(
        &self,
        trunk: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LandLogEntry>, CoordinatorError> {
        let guard = self.lock_state()?;
        let filtered: Vec<LandLogEntry> = guard
            .log
            .iter()
            .filter(|e| trunk.map(|t| e.trunk == t).unwrap_or(true))
            .cloned()
            .collect();
        if limit == 0 || filtered.len() <= limit {
            return Ok(filtered);
        }
        Ok(filtered[filtered.len() - limit..].to_vec())
    }

    pub fn list_modules(&self) -> Result<ModulesReport, CoordinatorError> {
        let guard = self.lock_state()?;
        let modules = guard
            .trunks
            .values()
            .map(|t| ModuleSummary {
                trunk: t.trunk.clone(),
                project: t.project.clone(),
                repo: t.repo.clone(),
                repo_id: t.repo_id.as_str().to_owned(),
                repo_path: t.repo_path.to_string_lossy().into_owned(),
                target_ref: t.target_ref.clone(),
                declaration_version: t.declaration_version,
                approved_checks: t
                    .approved_catalog
                    .keys()
                    .map(|k| k.as_str().to_owned())
                    .collect(),
                checks: t
                    .catalog
                    .checks()
                    .iter()
                    .map(|c| c.id.as_str().to_owned())
                    .collect(),
            })
            .collect();
        let active_signers = guard.signers.keys().cloned().collect();
        Ok(ModulesReport {
            modules,
            active_signers,
        })
    }

    pub fn open_pr(
        &self,
        trunk: &str,
        author: &str,
        title: &str,
        tip_ref: &str,
    ) -> Result<PullRequestRecord, CoordinatorError> {
        if title.trim().is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "PR title must be non-empty".to_owned(),
            ));
        }
        let mut guard = self.lock_state()?;
        let t = Self::trunk_mut(&mut guard, trunk)?;
        let base_oid = resolve_commit_oid(&t.repo_path, &t.target_ref)?;
        let id = t.next_pr_id;
        t.next_pr_id = id.saturating_add(1);
        let record = PullRequestRecord {
            id,
            trunk: trunk.to_owned(),
            author: author.to_owned(),
            title: title.to_owned(),
            base_ref: base_oid,
            tip_ref: tip_ref.to_owned(),
            merged: false,
            decision_digest: None,
            reviews: Vec::new(),
        };
        t.prs.insert(id, record.clone());
        Ok(record)
    }

    pub fn add_pr_review(
        &self,
        trunk: &str,
        pr_id: u64,
        reviewer: &str,
        verdict: &str,
    ) -> Result<PullRequestRecord, CoordinatorError> {
        if verdict.trim().is_empty() {
            return Err(CoordinatorError::InvalidArgument(
                "review verdict must be non-empty".to_owned(),
            ));
        }
        let mut guard = self.lock_state()?;
        let t = Self::trunk_mut(&mut guard, trunk)?;
        let pr = t
            .prs
            .get_mut(&pr_id)
            .ok_or_else(|| CoordinatorError::PrNotFound {
                trunk: trunk.to_owned(),
                pr_id,
            })?;
        pr.reviews.push(PrReview {
            reviewer: reviewer.to_owned(),
            verdict: verdict.to_owned(),
        });
        Ok(pr.clone())
    }

    pub fn pr_reviews(
        &self,
        trunk: &str,
        pr_id: u64,
    ) -> Result<Vec<PrReview>, CoordinatorError> {
        let guard = self.lock_state()?;
        let t = Self::trunk_ref(&guard, trunk)?;
        let pr = t
            .prs
            .get(&pr_id)
            .ok_or_else(|| CoordinatorError::PrNotFound {
                trunk: trunk.to_owned(),
                pr_id,
            })?;
        Ok(pr.reviews.clone())
    }

    pub fn merge_pr(
        &self,
        actor: &str,
        req: PrMergeRequest,
    ) -> Result<LandProposalOutcome, CoordinatorError> {
        let tip_ref = {
            let guard = self.lock_state()?;
            let t = Self::trunk_ref(&guard, &req.trunk)?;
            let pr = t
                .prs
                .get(&req.pr_id)
                .ok_or_else(|| CoordinatorError::PrNotFound {
                    trunk: req.trunk.clone(),
                    pr_id: req.pr_id,
                })?;
            pr.tip_ref.clone()
        };

        let outcome = self.propose_land(
            actor,
            LandProposalRequest {
                trunk: req.trunk.clone(),
                expected_base_ref: None,
                expected_declaration_version: req.expected_declaration_version,
                expected_scope: req.expected_scope,
                tip_ref,
                receipt: LandReceipt::Provided {
                    key_id: req.key_id,
                    envelope_bytes: req.envelope_bytes,
                },
                now: req.now,
                attempt: req.attempt,
                attempt_lands_once: false,
                source_bare_path: None,
            },
        )?;

        let mut guard = self.lock_state()?;
        if let Some(t) = guard.trunks.get_mut(&req.trunk) {
            if let Some(pr) = t.prs.get_mut(&req.pr_id) {
                pr.merged = true;
                pr.decision_digest = Some(hex_encode(&outcome.admission.decision_digest));
            }
        }
        Ok(outcome)
    }
}

/// The owner of `tip`'s unsettled slot, which is dead whenever a land asks: `propose_land` holds `land_lock` for its whole run, so no other attempt runs on this coordinator beside it, and a slot still open was left by an attempt that returned without settling it (a failed receipt write, a poisoned state) or by this coordinator before a restart.
fn dead_incumbent(queue: &Queue, tip: &Tip) -> Option<crate::queue::Ownership> {
    queue.get(tip).filter(|slot| slot.terminal().is_none()).map(|slot| slot.owner().clone())
}

fn observed_dead(owner: Option<&crate::queue::Ownership>) -> Option<Observation<'_>> {
    owner.map(|owner| Observation { owner, liveness: Liveness::Dead })
}

fn valid_target_ref(r: &str) -> bool {
    let Some(rest) = r.strip_prefix("refs/") else {
        return false;
    };
    !rest.is_empty()
        && !r.ends_with('/')
        && !r.ends_with('.')
        && !r.contains("//")
        && !r.contains("..")
        && !r.contains("@{")
        && !r
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b":~^?*[\\".contains(&b))
        && r.split('/')
            .all(|seg| !seg.starts_with('.') && !seg.ends_with(".lock"))
}

fn git_command(repo_path: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(fleetd_infra::child::QUIET_GIT)
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(repo_path)
        .args(args)
        .stdin(Stdio::null());
    cmd
}

fn run_git(mut cmd: Command, args: &[&str]) -> Result<std::process::Output, CoordinatorError> {
    cmd.output()
        .map_err(|e| CoordinatorError::RefUpdateFailed(format!("git {args:?}: {e}")))
}

fn git_cmd(repo_path: &Path, args: &[&str]) -> Result<std::process::Output, CoordinatorError> {
    run_git(git_command(repo_path, args), args)
}

fn fetch_command(dest_repo: &Path, source: &str, tip_ref: &str, config: &GateConfig) -> Command {
    let mut cmd = git_command(dest_repo, &["fetch", "--no-tags", "--end-of-options", source, tip_ref]);
    cmd.envs(config.fetch_stall_env());
    cmd
}

fn resolve_commit_oid(repo_path: &Path, spec: &str) -> Result<String, CoordinatorError> {
    if spec.trim().is_empty() || spec.starts_with('-') || spec.contains('\0') {
        return Err(CoordinatorError::InvalidArgument(format!(
            "invalid git ref '{spec}'"
        )));
    }
    let out = git_cmd(repo_path, &["rev-parse", "--verify", "--quiet", &format!("{spec}^{{commit}}")])?;
    if !out.status.success() {
        return Err(CoordinatorError::RefUpdateFailed(format!(
            "failed to resolve commit '{spec}' in {}",
            repo_path.display()
        )));
    }
    let hex = String::from_utf8(out.stdout)
        .map_err(|_| CoordinatorError::RefUpdateFailed("non-utf8 oid".to_owned()))?
        .trim()
        .to_owned();
    if hex.is_empty() {
        return Err(CoordinatorError::RefUpdateFailed(format!(
            "empty oid for '{spec}'"
        )));
    }
    Ok(hex)
}

fn resolve_tree_oid(repo_path: &Path, spec: &str) -> Result<String, CoordinatorError> {
    if spec.trim().is_empty() || spec.starts_with('-') || spec.contains('\0') {
        return Err(CoordinatorError::InvalidArgument(format!(
            "invalid git ref '{spec}'"
        )));
    }
    let out = git_cmd(repo_path, &["rev-parse", "--verify", "--quiet", &format!("{spec}^{{tree}}")])?;
    if !out.status.success() {
        return Err(CoordinatorError::RefUpdateFailed(format!(
            "failed to resolve tree '{spec}' in {}",
            repo_path.display()
        )));
    }
    let hex = String::from_utf8(out.stdout)
        .map_err(|_| CoordinatorError::RefUpdateFailed("non-utf8 tree oid".to_owned()))?
        .trim()
        .to_owned();
    if hex.is_empty() {
        return Err(CoordinatorError::RefUpdateFailed(format!(
            "empty tree oid for '{spec}'"
        )));
    }
    Ok(hex)
}

/// Whether `oid` is `of` or one of its ancestors.
fn is_ancestor(repo_path: &Path, oid: &str, of: &str) -> Result<bool, CoordinatorError> {
    let out = git_cmd(repo_path, &["merge-base", "--is-ancestor", oid, of])?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(CoordinatorError::RefUpdateFailed(format!("git merge-base {oid} {of}: {}", String::from_utf8_lossy(&out.stderr).trim()))),
    }
}

fn ensure_commit_present(
    dest_repo: &Path,
    source_bare: &Path,
    tip_ref: &str,
    config: &GateConfig,
) -> Result<(), CoordinatorError> {
    if tip_ref.is_empty()
        || tip_ref.starts_with('-')
        || tip_ref.starts_with('+')
        || tip_ref.contains("..")
        || tip_ref.contains("@{")
        || tip_ref
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b":*\\".contains(&b))
    {
        return Err(CoordinatorError::InvalidArgument(format!(
            "invalid git ref '{tip_ref}'"
        )));
    }
    if resolve_commit_oid(dest_repo, tip_ref).is_ok() {
        return Ok(());
    }
    if !source_bare.is_dir() {
        return Ok(());
    }
    let source_str = source_bare.to_string_lossy().into_owned();
    if source_str.is_empty() || source_str.starts_with('-') || source_str.contains('\0') {
        return Err(CoordinatorError::InvalidArgument(format!(
            "invalid source repo '{source_str}'"
        )));
    }
    let out = run_git(fetch_command(dest_repo, &source_str, tip_ref, config), &["fetch", tip_ref])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CoordinatorError::RefUpdateFailed(format!(
            "git fetch {tip_ref} from source store failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

fn cas_update_ref(
    repo_path: &Path,
    target_ref: &str,
    new_oid: &str,
    old_oid: &str,
) -> Result<(), CoordinatorError> {
    let out = git_cmd(repo_path, &["update-ref", target_ref, new_oid, old_oid])?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(CoordinatorError::RefUpdateFailed(format!(
            "git update-ref {target_ref} {new_oid} {old_oid} failed: {}",
            stderr.trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod fetch_stall_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    /// A read that a signal interrupted is retried, never fatal: a socket with a read timeout is not restarted after a
    /// signal, so EINTR can strike any blocking read here.
    fn read_retrying(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match stream.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn http_env(cmd: &Command) -> BTreeMap<String, String> {
        cmd.get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .filter(|(k, _)| k.starts_with("GIT_HTTP_LOW_SPEED"))
            .collect()
    }

    #[test]
    fn a_land_fetch_carries_the_fetch_stall_bound() {
        let cmd = fetch_command(Path::new("/dest"), "/src.git", "refs/heads/lane", &GateConfig::default());
        let env = http_env(&cmd);
        assert_eq!(env.get("GIT_HTTP_LOW_SPEED_TIME").map(String::as_str), Some("60"), "{env:?}");
        assert_eq!(env.get("GIT_HTTP_LOW_SPEED_LIMIT").map(String::as_str), Some("1000"), "{env:?}");
        let config = GateConfig { fetch_low_speed_time_s: 7, ..GateConfig::default() };
        let env = http_env(&fetch_command(Path::new("/dest"), "/src.git", "refs/heads/lane", &config));
        assert_eq!(env.get("GIT_HTTP_LOW_SPEED_TIME").map(String::as_str), Some("7"), "{env:?}");
    }

    #[test]
    fn zero_turns_the_bound_off_and_other_git_calls_carry_none() {
        for config in [
            GateConfig { fetch_low_speed_time_s: 0, ..GateConfig::default() },
            GateConfig { fetch_low_speed_limit_bps: 0, ..GateConfig::default() },
        ] {
            let env = http_env(&fetch_command(Path::new("/dest"), "/src.git", "refs/heads/lane", &config));
            assert!(env.is_empty(), "a 0 bound adds no stall env: {env:?}");
        }
        let env = http_env(&git_command(Path::new("/dest"), &["update-ref", "refs/heads/main", "a", "b"]));
        assert!(env.is_empty(), "only the fetch carries the bound: {env:?}");
    }

    #[test]
    fn a_fetch_from_a_remote_that_stops_sending_aborts_at_the_bound() {
        // Answer the discovery request's headers but not its body. Git must close first:
        // the server's timeout is only a deadlock guard, never a passing observation.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let port = addr.port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept fetch");
            stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut request = [0; 4096];
            let mut n = 0;
            while !request[..n].ends_with(b"\r\n\r\n") {
                let got = read_retrying(&mut stream, &mut request[n..]).expect("read fetch headers");
                assert_ne!(got, 0, "fetch never sent a complete request");
                n += got;
            }
            assert!(request.starts_with(b"GET /trunk.git/info/refs"));
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\n\r\n").unwrap();
            assert_eq!(read_retrying(&mut stream, &mut [0]).expect("fetch did not abandon the stalled response"), 0);
        });
        let dest = std::env::temp_dir().join(format!("fleetd-gates-fetch-stall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        let init = Command::new("git").args(["init", "-q"]).arg(&dest).output().expect("git init");
        assert!(init.status.success(), "git init: {init:?}");
        let config = GateConfig { fetch_low_speed_time_s: 1, ..GateConfig::default() };
        let url = format!("http://127.0.0.1:{port}/trunk.git");
        let mut cmd = fetch_command(&dest, &url, "refs/heads/main", &config);
        cmd.env("no_proxy", "*").env("NO_PROXY", "*").env_remove("http_proxy").env_remove("HTTP_PROXY");
        let out = cmd.env("LC_ALL", "C").output();
        // Unblock accept even if git failed before it connected. An empty request fails above.
        drop(TcpStream::connect(addr));
        let _ = std::fs::remove_dir_all(&dest);
        server.join().expect("server observed the stalled fetch close");
        let out = out.expect("run git fetch");
        assert!(!out.status.success(), "a stalled fetch must fail: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("Operation too slow"), "wrong fetch failure: {out:?}");
    }

    #[test]
    fn ensure_commit_present_refuses_leading_dash_upload_pack_rce() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-bridge-optinj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bare = dir.join("bare.git");
        let dest = dir.join("dest");
        let marker = dir.join("pwned");
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&bare).status().unwrap().success());
        assert!(Command::new("git").args(["init", "-q"]).arg(&dest).status().unwrap().success());
        let evil_ref = format!("--upload-pack=touch {}; false", marker.display());
        let res = ensure_commit_present(&dest, &bare, &evil_ref, &GateConfig::default());
        let pwned = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!pwned, "git fetch executed attacker --upload-pack payload via tip_ref!");
        assert!(matches!(res, Err(CoordinatorError::InvalidArgument(_))), "expected InvalidArgument, got {res:?}");
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn ensure_commit_present_refuses_refspec_overwrite_and_delete() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-w4-refspec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let bare = dir.join("bare.git");
        let dest = dir.join("dest");
        let evil = dir.join("evil");
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "-q", "--bare"])
            .arg(&bare)
            .status()
            .expect("git init bare")
            .success());
        assert!(Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "-q"])
            .arg(&dest)
            .status()
            .expect("git init dest")
            .success());
        assert!(Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "-q"])
            .arg(&evil)
            .status()
            .expect("git init evil")
            .success());

        git_ok(&dest, &["commit", "--allow-empty", "-q", "-m", "base"]);
        let base_sha = git_ok(&dest, &["rev-parse", "HEAD"]);
        git_ok(&dest, &["update-ref", "refs/heads/target", &base_sha]);

        git_ok(&evil, &["commit", "--allow-empty", "-q", "-m", "evil"]);
        let bare_str = bare.to_string_lossy().into_owned();
        git_ok(&evil, &["push", "-q", &bare_str, "HEAD:refs/heads/evil"]);

        let overwrite = ensure_commit_present(
            &dest,
            &bare,
            "+refs/heads/evil:refs/heads/target",
            &GateConfig::default(),
        );
        let after_overwrite = git_ok(&dest, &["rev-parse", "refs/heads/target"]);

        let delete = ensure_commit_present(
            &dest,
            &bare,
            ":refs/heads/target",
            &GateConfig::default(),
        );
        let after_delete = git_ok(&dest, &["rev-parse", "refs/heads/target"]);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            matches!(overwrite, Err(CoordinatorError::InvalidArgument(_))),
            "expected InvalidArgument for overwrite refspec, got {overwrite:?}"
        );
        assert_eq!(after_overwrite, base_sha, "fetch overwrote refs/heads/target before gate!");
        assert!(
            matches!(delete, Err(CoordinatorError::InvalidArgument(_))),
            "expected InvalidArgument for delete refspec, got {delete:?}"
        );
        assert_eq!(after_delete, base_sha, "fetch mutated refs/heads/target on delete refspec!");
    }

    #[test]
    fn valid_target_ref_refuses_refspec_metachars_and_malformed_paths() {
        assert!(valid_target_ref("refs/heads/main"));
        for bad in [
            "refs/heads/main:refs/heads/other",
            "refs/heads//main",
            "refs/heads/main/",
            "refs/heads/main.lock",
            "refs/heads/main@{0}",
            "refs/heads/*",
            "refs/heads/a~1",
            "refs/heads/a^1",
            "refs/heads/a\\b",
        ] {
            assert!(!valid_target_ref(bad), "expected {bad:?} to be rejected");
        }
    }
}
