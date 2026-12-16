#![forbid(unsafe_code)]
//! Duty 4 Judge evaluator (gen3 `scripts/run_judge.py` and `land/judge_receipt_envelope.py`; the declared
//! gate of `fabd/gate.py` is the sibling module `gate`): binds repository, base, tip, prospective tree, input cone,
//! detached Ed25519 receipt envelope, command execution (`managed-child` contract),
//! and behavioral failing-tooth proof into one mandatory gate decision.
//!
//! Gen3 references:
//! - `land/judge_receipt_envelope.py:21-170` (domain, canonical JSON, field obligations, verify)
//! - `scripts/run_judge.py:164-358` (behavioral tooth proof, static budgets, cone blob hashing)
//! - `fabd/gatereuse.py:20-89` (clean bracket and project/command binding)

pub use crate::runner::{
    default_scratch_root, ExecutionOutput, GateRunner, ManagedProcessRunner, ProcessOutcome, RunnerError,
    DEFAULT_GIT_PROGRAM, DEFAULT_SHELL_PROGRAM,
};
use crate::runner::{create_temp_dir, git_bounded};
use crate::{ArtifactTree, GitOid};
use fleetd_infra::crypto::{
    ed25519_sign, ed25519_verify, hex_decode_lower, hex_encode, sha256, valid_public_key,
};
use fleetd_infra::json::{decode_strict, encode, StrictDecodeError};
use fleetd_infra::time::{Deadline, UtcTimestamp};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Gen3 `land/judge_receipt_envelope.py:24` domain separation prefix.
pub const RECEIPT_DOMAIN: &[u8] = b"FLEET-JUDGE-RECEIPT-V1:";
/// Gen3 `land/judge_receipt_envelope.py:83` envelope kind.
pub const RECEIPT_KIND: &str = "JudgeReceiptEnvelope";
/// Gen3 `land/judge_receipt_envelope.py:21` asymmetric algorithm identifier.
pub const RECEIPT_ALG_ED25519: &str = "ed25519";
/// Gen3 `land/judge_receipt_envelope.py:35` safe integer ceiling (`2^53 - 1`).
pub const MAX_SAFE_INT: i64 = (1i64 << 53) - 1;

/// Named defaults for `GateConfig` (zero hidden literals in evaluation logic).
pub const DEFAULT_MAX_ENVELOPE_BYTES: usize = 256 * 1024;
pub const DEFAULT_MAX_RECEIPT_AGE: Duration = Duration::from_secs(3600);
pub const DEFAULT_MAX_FUTURE_SKEW: Duration = Duration::from_secs(60);
pub const DEFAULT_MAX_CHECKS: usize = 64;
pub const DEFAULT_MAX_CONE_ENTRIES: usize = 16_384;
pub const DEFAULT_MAX_CHANGED_PATHS: usize = 16_384;
pub const DEFAULT_MAX_RUN_TIMEOUT: Duration = Duration::from_secs(1800);
pub const DEFAULT_MAX_CLEANUP_GRACE: Duration = Duration::from_secs(60);
pub const DEFAULT_MAX_TOOTH_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_REQUIRED_ENVELOPE_VERSION: i64 = 1;
/// gen3 `judge.json:18` gives `contract.static` `timeout_s: 30`; laying the tree out is two git reads and two file
/// reads, so the same bound applies with the gate's own cleanup grace.
pub const DEFAULT_STATIC_CONTRACT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_STATIC_CONTRACT_CLEANUP_GRACE: Duration = Duration::from_secs(5);
/// How long one git read of the snapshot source may run, and the grace to verify its cleanup.
/// Gen3 `land.git.low_speed_limit_bps` (`fleetd/fab-defaults.json`): the bytes a second below which git's curl counts a
/// land's http(s) fetch as stalled (GIT_HTTP_LOW_SPEED_LIMIT). 0 turns the bound off.
pub const DEFAULT_FETCH_LOW_SPEED_LIMIT_BPS: u64 = 1000;
/// Gen3 `land.git.fetch_low_speed_time_s` (`fleetd/fab-defaults.json`, gen3 8515a13351): the seconds a land's fetch may
/// stay under the limit before git aborts it (GIT_HTTP_LOW_SPEED_TIME). A fetch has no remote-side work after its pack
/// to wait out, so it gets 60 s, not a push's 120 (12-03 3:26am PT: a land's GitHub fetch sat 3m25s). 0 turns it off.
pub const DEFAULT_FETCH_LOW_SPEED_TIME_S: u64 = 60;
/// The setting key that names `GateConfig::fetch_low_speed_time_s`.
pub const FETCH_LOW_SPEED_TIME_KEY: &str = "land.git.fetch_low_speed_time_s";
pub const DEFAULT_SNAPSHOT_GIT_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_SNAPSHOT_GIT_CLEANUP_GRACE: Duration = Duration::from_secs(5);
/// The most blob digests this process keeps for later snapshots (gen3 4ab95abc91 keys its derivations by blob sha): about
/// 100 bytes each, so this bound is about 12.5 MiB; past it the memo starts again empty. 12-07 heap census: it was 1 << 20
/// (about 100 MiB) and the census read it UNBOUNDED; a whole gen5 tree is 7828 blobs and two tips share all but the
/// blobs between them, so 1 << 17 holds many trees' worth.
pub const DEFAULT_SNAPSHOT_BLOB_MEMO_MAX: usize = 1 << 17;

/// The bound the last snapshot that kept a digest held the memo to, for the census.
static BLOB_MEMO_MAX: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(DEFAULT_SNAPSHOT_BLOB_MEMO_MAX);

/// Each blob's SHA-256, by its git object id, for every snapshot this process resolves: a blob id names its bytes, so a
/// digest read once answers every later pick of any tip that holds that blob (gen3 4ab95abc91: N picks of one tip read
/// each blob once, not once per pick). Process-wide because each pick builds its own source (bridge.rs inspect_select).
fn blob_digests() -> &'static Mutex<HashMap<String, [u8; 32]>> {
    static MEMO: OnceLock<Mutex<HashMap<String, [u8; 32]>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

const ENVELOPE_FIELDS: [&str; 7] = [
    "version",
    "kind",
    "alg",
    "key_id",
    "payload",
    "payload_sha256",
    "signature",
];
const SIGNED_BODY_FIELDS: [&str; 5] = ["alg", "key_id", "kind", "payload", "version"];
const PAYLOAD_FIELDS: [&str; 6] = [
    "repo_tree_oid",
    "head_oid",
    "cone_sha256",
    "checks_passed",
    "runner_attestation",
    "timestamp",
];

/// All policy limits, timeouts, and ceilings are caller-configurable with named defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateConfig {
    pub max_envelope_bytes: usize,
    pub max_receipt_age: Duration,
    pub max_future_skew: Duration,
    pub max_checks: usize,
    pub max_cone_entries: usize,
    pub max_changed_paths: usize,
    pub max_run_timeout: Duration,
    pub max_cleanup_grace: Duration,
    pub max_tooth_bytes: usize,
    pub max_output_bytes: usize,
    /// Bound on laying a bound tree out for a filesystem static contract (gen3 `judge.json:18`, `timeout_s: 30`).
    pub static_contract_timeout: Duration,
    pub static_contract_cleanup_grace: Duration,
    pub required_envelope_version: i64,
    pub required_envelope_kind: String,
    pub required_algorithm: String,
    pub require_tip_distinct_from_base: bool,
    /// `land.git.low_speed_limit_bps` for the land's fetch of a tip into the destination repository.
    pub fetch_low_speed_limit_bps: u64,
    /// `land.git.fetch_low_speed_time_s` (FETCH_LOW_SPEED_TIME_KEY).
    pub fetch_low_speed_time_s: u64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            max_envelope_bytes: DEFAULT_MAX_ENVELOPE_BYTES,
            max_receipt_age: DEFAULT_MAX_RECEIPT_AGE,
            max_future_skew: DEFAULT_MAX_FUTURE_SKEW,
            max_checks: DEFAULT_MAX_CHECKS,
            max_cone_entries: DEFAULT_MAX_CONE_ENTRIES,
            max_changed_paths: DEFAULT_MAX_CHANGED_PATHS,
            max_run_timeout: DEFAULT_MAX_RUN_TIMEOUT,
            max_cleanup_grace: DEFAULT_MAX_CLEANUP_GRACE,
            max_tooth_bytes: DEFAULT_MAX_TOOTH_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            static_contract_timeout: DEFAULT_STATIC_CONTRACT_TIMEOUT,
            static_contract_cleanup_grace: DEFAULT_STATIC_CONTRACT_CLEANUP_GRACE,
            required_envelope_version: DEFAULT_REQUIRED_ENVELOPE_VERSION,
            required_envelope_kind: RECEIPT_KIND.to_owned(),
            required_algorithm: RECEIPT_ALG_ED25519.to_owned(),
            require_tip_distinct_from_base: true,
            fetch_low_speed_limit_bps: DEFAULT_FETCH_LOW_SPEED_LIMIT_BPS,
            fetch_low_speed_time_s: DEFAULT_FETCH_LOW_SPEED_TIME_S,
        }
    }
}

impl GateConfig {
    /// The environment a land's fetch adds (gen3 land/reads.py `transfer_env(fetch=True)`): GIT_HTTP_LOW_SPEED_LIMIT and
    /// GIT_HTTP_LOW_SPEED_TIME, or nothing when either bound is 0 (git's own default, no stall bound).
    pub fn fetch_stall_env(&self) -> Vec<(&'static str, String)> {
        if self.fetch_low_speed_limit_bps == 0 || self.fetch_low_speed_time_s == 0 {
            return Vec::new();
        }
        vec![
            ("GIT_HTTP_LOW_SPEED_LIMIT", self.fetch_low_speed_limit_bps.to_string()),
            ("GIT_HTTP_LOW_SPEED_TIME", self.fetch_low_speed_time_s.to_string()),
        ]
    }
}

fn non_empty_trimmed(value: impl Into<String>) -> Option<String> {
    let value = value.into();
    (!value.trim().is_empty() && value.trim() == value).then_some(value)
}

/// Non-empty repository identity (matches Gen3 `FLEET_JUDGE_REPO_ID` / `runner_attestation.repo_id`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoId(String);

impl RepoId {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        non_empty_trimmed(value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Non-empty check identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CheckId(String);

impl CheckId {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        non_empty_trimmed(value).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated repository-relative path inside an input cone (Gen3 `judge_receipt_envelope.py:69-70`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConePath(String);

impl ConePath {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        if value.is_empty()
            || value.starts_with('/')
            || value.ends_with('/')
            || value.contains('\0')
            || value
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return None;
        }
        Some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Exact content-addressed input cone (`path -> blob sha256`) and changed paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputConeSpec {
    pub blobs: BTreeMap<ConePath, [u8; 32]>,
    pub changed_paths: Vec<ConePath>,
}

impl InputConeSpec {
    /// Compute `cone_sha256` byte-identically to Gen3 `land/judge_receipt_envelope.py:72`:
    /// `sha256(canonical_json({path: hex(blob_sha256)}))`.
    pub fn cone_sha256(&self) -> [u8; 32] {
        let mut pairs: Vec<(&str, String)> = self
            .blobs
            .iter()
            .map(|(k, v)| (k.as_str(), hex_encode(v)))
            .collect();
        pairs.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
        let mut out = Vec::new();
        out.push(b'{');
        for (idx, (k, v)) in pairs.iter().enumerate() {
            if idx > 0 {
                out.push(b',');
            }
            out.extend_from_slice(&encode(k).expect("string json encode"));
            out.push(b':');
            out.extend_from_slice(&encode(v).expect("string json encode"));
        }
        out.push(b'}');
        sha256(&[&out])
    }

    pub fn cone_sha256_hex(&self) -> String {
        hex_encode(&self.cone_sha256())
    }

    /// Filter tree blobs to the exact set of paths matched by any check's `input_patterns`
    /// (matching Gen3 `scripts/run_judge.py:332-336`).
    pub fn filter_for_checks(&self, checks: &[GateCheckSpec]) -> InputConeSpec {
        let blobs = self
            .blobs
            .iter()
            .filter(|(path, _)| {
                checks.iter().any(|check| {
                    check
                        .input_patterns
                        .iter()
                        .any(|pat| glob_match(pat, path.as_str()))
                })
            })
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        InputConeSpec {
            blobs,
            changed_paths: self.changed_paths.clone(),
        }
    }
}

/// Issue a Gen3-compatible Ed25519-signed `JudgeReceiptEnvelope` over the evaluated tree and cone.
#[allow(clippy::too_many_arguments)] // each argument is a distinct signed field in the Gen3 envelope
pub fn issue_signed_envelope(
    seed: &[u8; 32],
    key_id: &str,
    repo_id: &str,
    tree_hex: &str,
    tip_hex: &str,
    cone: &InputConeSpec,
    checks_passed: &[&str],
    ts_ms: i64,
) -> Result<Vec<u8>, GateRefusal> {
    let canonical = |v: &serde_json::Value, what: &str| -> Result<Vec<u8>, GateRefusal> {
        let bytes = encode(v).map_err(|_| GateRefusal::SnapshotError(format!("{what} encode")))?;
        canonical_json_from_strict_bytes(&bytes)
            .map_err(|e| GateRefusal::SnapshotError(e.to_owned()))
    };
    let blobs: serde_json::Map<String, serde_json::Value> = cone
        .blobs
        .iter()
        .map(|(path, digest)| (path.as_str().to_owned(), serde_json::Value::String(hex_encode(digest))))
        .collect();
    let payload = serde_json::json!({
        "checks_passed": checks_passed,
        "cone_sha256": cone.cone_sha256_hex(),
        "head_oid": tip_hex,
        "repo_tree_oid": tree_hex,
        "runner_attestation": {
            "cone_blobs": blobs,
            "repo_id": repo_id,
            "runner_id": "fleet-judge",
        },
        "timestamp": ts_ms,
    });
    let canonical_payload = canonical(&payload, "payload")?;
    let payload_sha_hex = hex_encode(&sha256(&[&canonical_payload]));
    let mut body = serde_json::json!({
        "alg": RECEIPT_ALG_ED25519,
        "key_id": key_id,
        "kind": RECEIPT_KIND,
        "payload": decode_strict(&canonical_payload)
            .map_err(|_| GateRefusal::SnapshotError("payload decode".to_owned()))?,
        "version": 1,
    });
    let signed_body = canonical(&body, "body")?;
    let mut signed_msg = Vec::from(RECEIPT_DOMAIN);
    signed_msg.extend_from_slice(&signed_body);
    body["payload_sha256"] = payload_sha_hex.into();
    body["signature"] = hex_encode(&ed25519_sign(seed, &signed_msg)).into();
    canonical(&body, "envelope")
}

/// Execution contract aligned with `fleetd_infra::managed_process::ManagedProcess`:
/// absolute program path, literal argv, explicit run timeout and group-cleanup grace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub run_timeout: Duration,
    pub cleanup_grace: Duration,
}

impl CommandSpec {
    pub fn digest(&self) -> [u8; 32] {
        let prog = self.program.to_string_lossy();
        let args: Vec<_> = self.args.iter().map(|a| a.to_string_lossy()).collect();
        let mut slices: Vec<&[u8]> = Vec::with_capacity(args.len() * 2 + 1);
        slices.push(prog.as_bytes());
        for arg in &args {
            slices.push(b"\0");
            slices.push(arg.as_bytes());
        }
        sha256(&slices)
    }
}

/// Mandatory failing-tooth proof specification for behavioral checks
/// (`scripts/run_judge.py:178-179,293-304`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToothSpec {
    pub tooth_path: ConePath,
    pub tooth_bytes: Vec<u8>,
    pub tooth_sha256: [u8; 32],
    pub expected_exit_code: i32,
    pub expected_failure_marker: String,
    pub forbidden_markers: Vec<String>,
    pub tooth_command: CommandSpec,
}

/// Behavioral checks require a failing-tooth proof; static budgets need no mutation ritual.
///
/// A static budget's command prints its measurement (a non-negative integer, the first word of its output, as
/// `wc -l` prints it); the check passes only when `0 < measurement <= max_budget` (gen3
/// `scripts/run_judge.py:189-193`: the static contract holds only within its line budget, and an EMPTY contract
/// fails that budget's `0 <` lower bound). Output with no measurement is unreadable, never a pass.
///
/// The static contract is a FILESYSTEM invariant, not a command's output (gen3 `judge.json:10-18`:
/// `contract.static` carries `invariant: "static_contract"` and `max_lines` and no `cmd`; `scripts/run_judge.py:189-193`
/// reads `AGENTS.md` under the evaluated tree). `StaticContract` carries that read: `max_lines` is the budget and
/// `agents_path` is the contract's path inside the bound tree. The constructor reads the bound artefact tree the same
/// way gen3's `execute()` does, and nothing is spawned for it.
#[allow(clippy::large_enum_variant)] // a catalog holds tens of checks; boxing buys nothing and costs every caller
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckKind {
    Behavioral(ToothSpec),
    StaticBudget { max_budget: u64 },
    StaticContract(StaticContractSpec),
}

/// One filesystem static contract (gen3 `judge.json:10-18`, `scripts/run_judge.py:189-193`).
///
/// gen3's tree holds `AGENTS.md` as the contract and `CLAUDE.md` as a symlink whose target is exactly `AGENTS.md`
/// (`scripts/run_judge.py:191-192`). Both names are settings: `agents_path` and `claude_path` are repo-relative, and
/// `claude_target` is the link text gen3 compares with `os.readlink` (it compares the stored target, never the
/// resolved file). The port measures `agents_path` in the bound tree and checks `claude_path` is a symlink to exactly
/// `claude_target`; gen3's `judge.json` names `AGENTS.md`, `CLAUDE.md` and `AGENTS.md` for those three.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticContractSpec {
    pub max_lines: u64,
    pub agents_path: ConePath,
    pub claude_path: ConePath,
    pub claude_target: String,
}

impl StaticContractSpec {
    /// The digest recorded for a contract check in place of a command digest: the contract's own parameters, so a
    /// changed budget or path changes the record. gen3 has no command for this check, so there is no argv to hash.
    pub fn digest(&self) -> [u8; 32] {
        sha256(&[
            b"FLEET-STATIC-CONTRACT-V1:",
            &self.max_lines.to_be_bytes(),
            self.agents_path.as_str().as_bytes(),
            b"\0",
            self.claude_path.as_str().as_bytes(),
            b"\0",
            self.claude_target.as_bytes(),
        ])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateCheckSpec {
    pub id: CheckId,
    pub kind: CheckKind,
    /// The command a `Behavioral` or `StaticBudget` check runs. A `StaticContract` check carries NO command, exactly
    /// as gen3's `contract.static` entry carries none (`judge.json:10-18` has `invariant` and `max_lines`, no `cmd`);
    /// its `None` is what stops a caller from inventing a command the contract never executed.
    pub command: Option<CommandSpec>,
    pub input_patterns: Vec<String>,
}

/// Detached receipt envelope bytes plus caller-configured trust anchor (never embedded in receipt).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptEvidence {
    pub envelope_bytes: Vec<u8>,
    pub expected_key_id: String,
    pub trusted_verifying_key: [u8; 32],
}

/// Every deciding binding is required and non-optional: a caller cannot omit
/// `repo_id`, `base`, `tip`, `tree`, `cone`, `checks`, `receipt`, or `now` and still pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRequest {
    pub expected_repo_id: RepoId,
    pub expected_base: GitOid,
    pub expected_tip: GitOid,
    pub expected_tree: ArtifactTree,
    pub cone: InputConeSpec,
    pub checks: Vec<GateCheckSpec>,
    pub receipt: ReceiptEvidence,
    pub now: UtcTimestamp,
}

/// Trusted catalog of gate checks owned by the gate authority (never supplied by requests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckCatalog {
    checks: Vec<GateCheckSpec>,
}

impl CheckCatalog {
    pub fn new(checks: Vec<GateCheckSpec>) -> Self {
        Self { checks }
    }

    pub fn checks(&self) -> &[GateCheckSpec] {
        &self.checks
    }

    pub fn select_for_paths(&self, changed_paths: &[ConePath]) -> Vec<GateCheckSpec> {
        self.checks
            .iter()
            .filter(|check| {
                check.input_patterns.iter().any(|pat| {
                    changed_paths
                        .iter()
                        .any(|path| glob_match(pat, path.as_str()))
                })
            })
            .cloned()
            .collect()
    }
}

/// Ground-truth repository snapshot derived from a real git repository on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSnapshot {
    pub repo_id: RepoId,
    pub base: GitOid,
    pub tip: GitOid,
    pub tree: ArtifactTree,
    pub cone: InputConeSpec,
    pub base_is_ancestor_of_tip: bool,
}

/// Authoritative snapshot source deriving bindings directly from a repository.
pub trait GateSnapshotSource {
    fn resolve_snapshot(&self, base_ref: &str, tip_ref: &str) -> Result<RepoSnapshot, GateRefusal>;
}

/// Production git-backed snapshot source reading directly from a repository on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepoSnapshotSource {
    pub repo_id: RepoId,
    pub repo_path: PathBuf,
    pub git_program: PathBuf,
    pub shell_program: PathBuf,
    pub scratch_root: PathBuf,
    /// Each git read ends by this, or the snapshot is refused (`SnapshotError`), never awaited forever.
    pub git_timeout: Duration,
    pub git_cleanup_grace: Duration,
    /// The bound on the process's blob digest memo (`DEFAULT_SNAPSHOT_BLOB_MEMO_MAX`).
    pub blob_memo_max: usize,
}

/// One git read's exit (`None`: stopped at its deadline) and stdout.
struct GitRead {
    exit: Option<i32>,
    stdout: Vec<u8>,
}

impl GitRead {
    fn success(&self) -> bool {
        self.exit == Some(0)
    }
}

impl GitRepoSnapshotSource {
    pub fn new(repo_id: RepoId, repo_path: PathBuf) -> Self {
        Self {
            repo_id,
            repo_path,
            git_program: PathBuf::from(DEFAULT_GIT_PROGRAM),
            shell_program: PathBuf::from(DEFAULT_SHELL_PROGRAM),
            scratch_root: default_scratch_root(),
            git_timeout: DEFAULT_SNAPSHOT_GIT_TIMEOUT,
            git_cleanup_grace: DEFAULT_SNAPSHOT_GIT_CLEANUP_GRACE,
            blob_memo_max: DEFAULT_SNAPSHOT_BLOB_MEMO_MAX,
        }
    }

    fn run_git(&self, scratch: &std::path::Path, args: &[&str]) -> Result<GitRead, GateRefusal> {
        if !self.git_program.is_absolute() {
            return Err(GateRefusal::SnapshotError("git_program must be absolute".to_owned()));
        }
        let start = Instant::now();
        let until = Deadline::from_start(start, self.git_timeout)
            .and_then(|run| Deadline::from_start(run.instant(), self.git_cleanup_grace).map(|clean| (run, clean)))
            .ok_or_else(|| GateRefusal::SnapshotError("git deadline overflow".to_owned()))?;
        let mut argv = vec![OsString::from("-C"), self.repo_path.clone().into_os_string()];
        argv.extend(args.iter().map(OsString::from));
        let out = git_bounded(&self.shell_program, &self.git_program, scratch, scratch, &[], &argv, until)
            .map_err(|e| GateRefusal::SnapshotError(format!("git {args:?}: {e}")))?;
        if out.exit.is_none() {
            return Err(GateRefusal::SnapshotError(format!("git {args:?}: no exit by git_timeout")));
        }
        Ok(GitRead { exit: out.exit, stdout: out.stdout })
    }

    fn rev_parse_oid(
        &self,
        scratch: &std::path::Path,
        spec: &str,
        err: GateRefusal,
    ) -> Result<(String, GitOid), GateRefusal> {
        let out = self.run_git(scratch, &["rev-parse", "--verify", "--quiet", spec])?;
        if !out.success() {
            return Err(err);
        }
        let hex = String::from_utf8(out.stdout).map_err(|_| err.clone())?.trim().to_owned();
        let oid = GitOid::from_hex(&hex).ok_or(err)?;
        Ok((hex, oid))
    }
}

fn valid_git_ref_arg(r: &str) -> bool {
    !r.trim().is_empty() && r.trim() == r && !r.starts_with('-') && !r.contains('\0')
}

impl GateSnapshotSource for GitRepoSnapshotSource {
    fn resolve_snapshot(&self, base_ref: &str, tip_ref: &str) -> Result<RepoSnapshot, GateRefusal> {
        if !valid_git_ref_arg(base_ref) {
            return Err(GateRefusal::InvalidBaseCommit);
        }
        if !valid_git_ref_arg(tip_ref) {
            return Err(GateRefusal::InvalidTipCommit);
        }
        let scratch_guard = create_temp_dir(&self.scratch_root, "fleetd-gate-snapshot")
            .map_err(|e| GateRefusal::SnapshotError(format!("{e:?}")))?;
        let scratch = scratch_guard.0.as_path();
        let (base_hex, base) =
            self.rev_parse_oid(scratch, &format!("{base_ref}^{{commit}}"), GateRefusal::InvalidBaseCommit)?;
        let (tip_hex, tip) =
            self.rev_parse_oid(scratch, &format!("{tip_ref}^{{commit}}"), GateRefusal::InvalidTipCommit)?;

        let anc = self.run_git(scratch, &["merge-base", "--is-ancestor", &base_hex, &tip_hex])?;
        match anc.exit {
            Some(0) => {}
            Some(1) => return Err(GateRefusal::BaseNotAncestorOfTip),
            _ => return Err(GateRefusal::SnapshotError("git merge-base failed".to_owned())),
        }

        let (tree_hex, tree_oid) = self.rev_parse_oid(
            scratch,
            &format!("{tip_hex}^{{tree}}"),
            GateRefusal::SnapshotError("failed to resolve tip tree".to_owned()),
        )?;
        let tree = ArtifactTree(tree_oid);

        // -z: NUL-delimited and unquoted, so a non-ASCII or control-character name is read as itself.
        let diff_out =
            self.run_git(scratch, &["diff", "--name-only", "-z", "--no-renames", &format!("{base_hex}..{tip_hex}")])?;
        if !diff_out.success() {
            return Err(GateRefusal::SnapshotError("git diff failed".to_owned()));
        }
        let diff_text = String::from_utf8(diff_out.stdout)
            .map_err(|_| GateRefusal::SnapshotError("non-utf8 changed path".to_owned()))?;
        let mut path_set = BTreeSet::new();
        for line in diff_text.split('\0').filter(|l| !l.is_empty()) {
            let cp = ConePath::new(line)
                .ok_or_else(|| GateRefusal::SnapshotError(format!("invalid changed path: {line}")))?;
            path_set.insert(cp);
        }
        if path_set.is_empty() {
            return Err(GateRefusal::EmptyChangedPaths);
        }
        let changed_paths: Vec<ConePath> = path_set.into_iter().collect();

        // Hash every blob in the evaluated snapshot tree (Gen3 scripts/run_judge.py:155-160, 332-345).
        // Deleted paths are absent from the tree and carry no synthetic sentinel.
        let ls_out = self.run_git(scratch, &["ls-tree", "-r", "-z", &tree_hex])?;
        if !ls_out.success() {
            return Err(GateRefusal::SnapshotError("git ls-tree failed".to_owned()));
        }
        let mut blobs = BTreeMap::new();
        for record in ls_out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let tab = record
                .iter()
                .position(|b| *b == b'\t')
                .ok_or_else(|| GateRefusal::SnapshotError("malformed ls-tree record".to_owned()))?;
            let meta = std::str::from_utf8(&record[..tab])
                .map_err(|_| GateRefusal::SnapshotError("non-utf8 ls-tree metadata".to_owned()))?;
            let path_str = std::str::from_utf8(&record[tab + 1..])
                .map_err(|_| GateRefusal::SnapshotError("non-utf8 tree path".to_owned()))?;
            let mut parts = meta.split_whitespace();
            let _mode = parts.next();
            let kind = parts.next();
            let blob_oid = parts.next();
            if kind != Some("blob") {
                continue;
            }
            let blob_oid = blob_oid
                .ok_or_else(|| GateRefusal::SnapshotError("missing blob oid in ls-tree".to_owned()))?;
            let cp = ConePath::new(path_str)
                .ok_or_else(|| GateRefusal::SnapshotError(format!("invalid tree path: {path_str}")))?;
            let known = blob_digests().lock().unwrap_or_else(|p| p.into_inner()).get(blob_oid).copied();
            let digest = match known {
                Some(d) => d,
                None => {
                    let cat = self.run_git(scratch, &["cat-file", "blob", blob_oid])?;
                    if !cat.success() {
                        return Err(GateRefusal::SnapshotError(format!("failed to read blob {}", cp.as_str())));
                    }
                    let d = sha256(&[&cat.stdout]);
                    let mut memo = blob_digests().lock().unwrap_or_else(|p| p.into_inner());
                    BLOB_MEMO_MAX.store(self.blob_memo_max, std::sync::atomic::Ordering::Relaxed);
                    if memo.len() >= self.blob_memo_max {
                        memo.clear();
                    }
                    if self.blob_memo_max > 0 {
                        memo.insert(blob_oid.to_owned(), d);
                    }
                    d
                }
            };
            blobs.insert(cp, digest);
        }

        Ok(RepoSnapshot {
            repo_id: self.repo_id.clone(),
            base,
            tip,
            tree,
            cone: InputConeSpec { blobs, changed_paths },
            base_is_ancestor_of_tip: true,
        })
    }
}

/// Real path glob matcher supporting `*`, `?`, and `**` segments.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    if pattern.is_empty() || path.is_empty() {
        return false;
    }
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    let p_len = pat_segs.len();
    let s_len = path_segs.len();
    let mut dp = vec![vec![false; s_len + 1]; p_len + 1];
    dp[0][0] = true;
    for i in 1..=p_len {
        if pat_segs[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=s_len {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=s_len {
                if dp[i - 1][j - 1] && segment_match(pat_segs[i - 1], path_segs[j - 1]) {
                    dp[i][j] = true;
                }
            }
        }
    }
    dp[p_len][s_len]
}

fn segment_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckExecutionRecord {
    pub check_id: CheckId,
    pub is_behavioral: bool,
    pub command_sha256: [u8; 32],
    pub tooth_sha256: Option<[u8; 32]>,
    pub positive_exit: i32,
    pub tooth_exit: Option<i32>,
}

/// Proof of a fully-bound, executed, and verified gate admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateAdmission {
    pub repo_id: RepoId,
    pub base: GitOid,
    pub tip: GitOid,
    pub tree: ArtifactTree,
    pub cone_sha256: [u8; 32],
    pub receipt_sha256: [u8; 32],
    pub envelope_timestamp_ms: i64,
    pub checks: Vec<CheckExecutionRecord>,
    pub decision_digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRefusal {
    InvalidConfig(&'static str),
    EmptyChecks,
    TooManyChecks,
    DuplicateCheckId(CheckId),
    EmptyCone,
    TooManyConeEntries,
    EmptyChangedPaths,
    TooManyChangedPaths,
    TipEqualsBase,
    InvalidCommand { check_id: CheckId, reason: &'static str },
    EmptyInputPatterns { check_id: CheckId },
    MissingReceipt,
    EnvelopeTooLarge,
    InvalidJson,
    DuplicateJsonKey,
    MalformedEnvelope(&'static str),
    UnsupportedVersion,
    KindMismatch,
    AlgorithmMismatch,
    KeyIdMismatch,
    InvalidTrustedKey,
    PayloadDigestMismatch,
    InvalidSignature,
    MalformedPayload(&'static str),
    UnexpectedPayloadField(String),
    RepoIdMismatch,
    TreeMismatch,
    TipMismatch,
    ConeDigestMismatch,
    ConeBlobsMismatch,
    MissingRequiredCheck(CheckId),
    DuplicateChecksPassed,
    ReceiptExpired,
    ReceiptFromFuture,
    MissingToothProof {
        check_id: CheckId,
    },
    ToothDigestMismatch {
        check_id: CheckId,
    },
    ToothTooLarge {
        check_id: CheckId,
    },
    InvalidToothSpec {
        check_id: CheckId,
        reason: &'static str,
    },
    InvalidContractSpec {
        check_id: CheckId,
        reason: &'static str,
    },
    RunnerFailed {
        check_id: CheckId,
        error: RunnerError,
    },
    CheckTimedOut {
        check_id: CheckId,
    },
    CheckSignaled {
        check_id: CheckId,
        signal: i32,
    },
    CheckFailed {
        check_id: CheckId,
        exit_code: i32,
    },
    ToothTimedOut {
        check_id: CheckId,
    },
    ToothSignaled {
        check_id: CheckId,
        signal: i32,
    },
    ToothApplyFailed {
        check_id: CheckId,
        reason: String,
    },
    VacuousBehavioralCheck {
        check_id: CheckId,
    },
    ToothUnexpectedExit {
        check_id: CheckId,
        expected: i32,
        actual: i32,
    },
    ToothMissingFailureMarker {
        check_id: CheckId,
    },
    ToothForbiddenMarkerPresent {
        check_id: CheckId,
    },
    OutputTooLarge {
        check_id: CheckId,
    },
    StaticBudgetUnreadable {
        check_id: CheckId,
    },
    StaticBudgetEmpty {
        check_id: CheckId,
    },
    StaticBudgetExceeded {
        check_id: CheckId,
        measured: u64,
        max_budget: u64,
    },
    /// The bound tree could not be laid out or a contract file could not be read (gen3 `read_text` raises, and the
    /// snapshot checkout can fail): unproved, never a pass.
    StaticContractUnreadable {
        check_id: CheckId,
        reason: &'static str,
    },
    /// gen3 `scripts/run_judge.py:190`: `contract.is_file()` is false — `agents_path` is absent or not a regular file.
    StaticContractMissing {
        check_id: CheckId,
        path: ConePath,
    },
    StaticContractNotAFile {
        check_id: CheckId,
        path: ConePath,
    },
    /// `agents_path` is a symlink whose file lies outside the bound tree (an absolute host path, or a relative one that
    /// climbs out): measuring it would judge a host file the receipt never bound. gen3 follows such a link and measures
    /// the host file (`Path.is_file()`/`read_text()`); the port refuses it, a deliberate departure.
    StaticContractOutsideTree {
        check_id: CheckId,
        path: ConePath,
    },
    /// gen3 `scripts/run_judge.py:191`: `(root / "CLAUDE.md").is_symlink()` is false, or the link cannot be read.
    StaticContractMissingSymlink {
        check_id: CheckId,
        path: ConePath,
    },
    StaticContractNotSymlink {
        check_id: CheckId,
        path: ConePath,
    },
    /// gen3 `scripts/run_judge.py:192`: `os.readlink(...) == "AGENTS.md"` is false; the stored target is compared.
    StaticContractWrongSymlinkTarget {
        check_id: CheckId,
        path: ConePath,
        expected: String,
        actual: String,
    },
    InvalidBaseCommit,
    InvalidTipCommit,
    BaseNotAncestorOfTip,
    SnapshotError(String),
    ChangedPathsMismatch,
    ConeMissingMatchedPath { check_id: CheckId, path: ConePath },
    UncoveredChangedPath(ConePath),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Allow(GateAdmission),
    Refuse(GateRefusal),
}

struct VerifiedReceipt {
    receipt_sha256: [u8; 32],
    envelope_timestamp_ms: i64,
}

#[derive(Debug, Clone)]
pub struct GateEvaluator {
    config: GateConfig,
}

impl GateEvaluator {
    pub fn new(config: GateConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GateConfig {
        &self.config
    }

    /// Evaluate all mandatory bindings, authenticate the detached receipt envelope,
    /// execute every check (plus failing-tooth proof for behavioral checks), and return
    /// either a fully-bound `GateAdmission` or a specific typed `GateRefusal`.
    pub fn evaluate(&self, req: &GateRequest, runner: &dyn GateRunner) -> GateDecision {
        self.evaluate_inner(req, runner, &BTreeSet::new())
    }

    fn evaluate_inner(
        &self,
        req: &GateRequest,
        runner: &dyn GateRunner,
        deleted_paths: &BTreeSet<ConePath>,
    ) -> GateDecision {
        match self.evaluate_result(req, runner, deleted_paths) {
            Ok(admission) => GateDecision::Allow(admission),
            Err(refusal) => GateDecision::Refuse(refusal),
        }
    }

    fn evaluate_result(
        &self,
        req: &GateRequest,
        runner: &dyn GateRunner,
        deleted_paths: &BTreeSet<ConePath>,
    ) -> Result<GateAdmission, GateRefusal> {
        self.validate_config()?;
        self.validate_request(req, deleted_paths)?;
        let verified = self.verify_receipt(req)?;
        let records = self.execute_checks(req, runner)?;
        let cone_sha256 = req.cone.cone_sha256();
        let decision_digest = compute_decision_digest(
            &req.expected_repo_id,
            &cone_sha256,
            &verified.receipt_sha256,
            verified.envelope_timestamp_ms,
            &records,
        );
        Ok(GateAdmission {
            repo_id: req.expected_repo_id.clone(),
            base: req.expected_base,
            tip: req.expected_tip,
            tree: req.expected_tree,
            cone_sha256,
            receipt_sha256: verified.receipt_sha256,
            envelope_timestamp_ms: verified.envelope_timestamp_ms,
            checks: records,
            decision_digest,
        })
    }

    fn resolve_checked_snapshot(
        source: &dyn GateSnapshotSource,
        base_ref: &str,
        tip_ref: &str,
    ) -> Result<(RepoSnapshot, BTreeSet<ConePath>), GateRefusal> {
        let snapshot = source.resolve_snapshot(base_ref, tip_ref)?;
        if !snapshot.base_is_ancestor_of_tip {
            return Err(GateRefusal::BaseNotAncestorOfTip);
        }
        let deleted_paths = snapshot
            .cone
            .changed_paths
            .iter()
            .filter(|p| !snapshot.cone.blobs.contains_key(*p))
            .cloned()
            .collect();
        Ok((snapshot, deleted_paths))
    }

    /// Production snapshot-driven caller: derives repo identity, base, tip, tree,
    /// changed paths, and cone blob hashes from `source`, selects checks strictly
    /// from `catalog`, and evaluates them via `runner`.
    #[allow(clippy::too_many_arguments)] // each argument is a distinct binding the caller owns
    pub fn evaluate_snapshot(
        &self,
        source: &dyn GateSnapshotSource,
        base_ref: &str,
        tip_ref: &str,
        catalog: &CheckCatalog,
        receipt: ReceiptEvidence,
        now: UtcTimestamp,
        runner: &dyn GateRunner,
    ) -> GateDecision {
        let (snapshot, deleted_paths) = match Self::resolve_checked_snapshot(source, base_ref, tip_ref) {
            Ok(v) => v,
            Err(refusal) => return GateDecision::Refuse(refusal),
        };
        let checks = catalog.select_for_paths(&snapshot.cone.changed_paths);
        let cone = snapshot.cone.filter_for_checks(&checks);
        let req = GateRequest {
            expected_repo_id: snapshot.repo_id,
            expected_base: snapshot.base,
            expected_tip: snapshot.tip,
            expected_tree: snapshot.tree,
            cone,
            checks,
            receipt,
            now,
        };
        self.evaluate_inner(&req, runner, &deleted_paths)
    }

    /// Verify a request against an authoritative git snapshot and trusted catalog before evaluation.
    pub fn evaluate_request_with_snapshot(
        &self,
        req: &GateRequest,
        source: &dyn GateSnapshotSource,
        base_ref: &str,
        tip_ref: &str,
        catalog: &CheckCatalog,
        runner: &dyn GateRunner,
    ) -> GateDecision {
        let (snapshot, deleted_paths) = match Self::resolve_checked_snapshot(source, base_ref, tip_ref) {
            Ok(v) => v,
            Err(refusal) => return GateDecision::Refuse(refusal),
        };
        if req.expected_repo_id != snapshot.repo_id {
            return GateDecision::Refuse(GateRefusal::RepoIdMismatch);
        }
        if req.expected_base != snapshot.base {
            return GateDecision::Refuse(GateRefusal::InvalidBaseCommit);
        }
        if req.expected_tip != snapshot.tip {
            return GateDecision::Refuse(GateRefusal::TipMismatch);
        }
        if req.expected_tree != snapshot.tree {
            return GateDecision::Refuse(GateRefusal::TreeMismatch);
        }
        let req_paths: BTreeSet<&ConePath> = req.cone.changed_paths.iter().collect();
        let snap_paths: BTreeSet<&ConePath> = snapshot.cone.changed_paths.iter().collect();
        if req_paths != snap_paths || req.cone.changed_paths.len() != req_paths.len() {
            return GateDecision::Refuse(GateRefusal::ChangedPathsMismatch);
        }
        let required_checks = catalog.select_for_paths(&snapshot.cone.changed_paths);
        let expected_cone = snapshot.cone.filter_for_checks(&required_checks);
        if expected_cone.blobs.iter().any(|(p, h)| req.cone.blobs.get(p) != Some(h)) {
            return GateDecision::Refuse(GateRefusal::ConeBlobsMismatch);
        }
        if let Some(missing) = required_checks.iter().find(|r| !req.checks.contains(r)) {
            return GateDecision::Refuse(GateRefusal::MissingRequiredCheck(missing.id.clone()));
        }
        self.evaluate_inner(req, runner, &deleted_paths)
    }

    fn validate_config(&self) -> Result<(), GateRefusal> {
        let checks = [
            (self.config.max_envelope_bytes > 0, "max_envelope_bytes must be > 0"),
            (self.config.max_checks > 0, "max_checks must be > 0"),
            (self.config.max_cone_entries > 0, "max_cone_entries must be > 0"),
            (self.config.max_changed_paths > 0, "max_changed_paths must be > 0"),
            (!self.config.max_run_timeout.is_zero(), "max_run_timeout must be > 0"),
            (!self.config.max_cleanup_grace.is_zero(), "max_cleanup_grace must be > 0"),
            (self.config.max_tooth_bytes > 0, "max_tooth_bytes must be > 0"),
            (self.config.max_output_bytes > 0, "max_output_bytes must be > 0"),
            (!self.config.required_envelope_kind.trim().is_empty(), "required_envelope_kind must be non-empty"),
            (!self.config.required_algorithm.trim().is_empty(), "required_algorithm must be non-empty"),
        ];
        for (ok, msg) in checks {
            if !ok {
                return Err(GateRefusal::InvalidConfig(msg));
            }
        }
        Ok(())
    }

    fn validate_request(
        &self,
        req: &GateRequest,
        deleted_paths: &BTreeSet<ConePath>,
    ) -> Result<(), GateRefusal> {
        if self.config.require_tip_distinct_from_base && req.expected_tip == req.expected_base {
            return Err(GateRefusal::TipEqualsBase);
        }
        if req.cone.blobs.is_empty() {
            return Err(GateRefusal::EmptyCone);
        }
        if req.cone.blobs.len() > self.config.max_cone_entries {
            return Err(GateRefusal::TooManyConeEntries);
        }
        if req.cone.changed_paths.is_empty() {
            return Err(GateRefusal::EmptyChangedPaths);
        }
        if req.cone.changed_paths.len() > self.config.max_changed_paths {
            return Err(GateRefusal::TooManyChangedPaths);
        }
        if req.checks.is_empty() {
            return Err(GateRefusal::EmptyChecks);
        }
        if req.checks.len() > self.config.max_checks {
            return Err(GateRefusal::TooManyChecks);
        }
        let mut seen = BTreeSet::new();
        for check in &req.checks {
            if !seen.insert(check.id.clone()) {
                return Err(GateRefusal::DuplicateCheckId(check.id.clone()));
            }
            if check.input_patterns.is_empty()
                || check.input_patterns.iter().any(|p| p.trim().is_empty())
            {
                return Err(GateRefusal::EmptyInputPatterns {
                    check_id: check.id.clone(),
                });
            }
            if let Some(cmd) = &check.command {
                self.validate_command(&check.id, cmd)?;
            }
            if let CheckKind::Behavioral(tooth) = &check.kind {
                self.validate_tooth(&check.id, check.command.as_ref(), tooth)?;
            }
            if let CheckKind::StaticContract(contract) = &check.kind {
                // gen3 `judge.json:10-18` gives the contract no `cmd`: a command on it would be a command the
                // contract never executed, so it is refused rather than ignored.
                if check.command.is_some() {
                    return Err(GateRefusal::InvalidContractSpec {
                        check_id: check.id.clone(),
                        reason: "static contract carries no command",
                    });
                }
                self.validate_static_contract(&check.id, contract)?;
            } else if check.command.is_none() {
                return Err(GateRefusal::InvalidCommand {
                    check_id: check.id.clone(),
                    reason: "check requires a command",
                });
            }
            for changed in &req.cone.changed_paths {
                if !deleted_paths.contains(changed)
                    && check
                        .input_patterns
                        .iter()
                        .any(|pat| glob_match(pat, changed.as_str()))
                    && !req.cone.blobs.contains_key(changed)
                {
                    return Err(GateRefusal::ConeMissingMatchedPath {
                        check_id: check.id.clone(),
                        path: changed.clone(),
                    });
                }
            }
        }
        for changed in &req.cone.changed_paths {
            let covered = req.checks.iter().any(|check| {
                check
                    .input_patterns
                    .iter()
                    .any(|pat| glob_match(pat, changed.as_str()))
            });
            if !covered {
                return Err(GateRefusal::UncoveredChangedPath(changed.clone()));
            }
        }
        Ok(())
    }

    fn validate_command(&self, check_id: &CheckId, cmd: &CommandSpec) -> Result<(), GateRefusal> {
        for (ok, reason) in [
            (cmd.program.is_absolute(), "program must be an absolute path"),
            (!cmd.run_timeout.is_zero() && cmd.run_timeout <= self.config.max_run_timeout, "run_timeout out of bounds"),
            (!cmd.cleanup_grace.is_zero() && cmd.cleanup_grace <= self.config.max_cleanup_grace, "cleanup_grace out of bounds"),
        ] {
            if !ok {
                return Err(GateRefusal::InvalidCommand { check_id: check_id.clone(), reason });
            }
        }
        Ok(())
    }

    fn validate_static_contract(
        &self,
        check_id: &CheckId,
        contract: &StaticContractSpec,
    ) -> Result<(), GateRefusal> {
        if self.config.static_contract_timeout.is_zero() || self.config.static_contract_timeout > self.config.max_run_timeout {
            return Err(GateRefusal::InvalidConfig("static_contract_timeout out of bounds"));
        }
        if self.config.static_contract_cleanup_grace.is_zero() || self.config.static_contract_cleanup_grace > self.config.max_cleanup_grace {
            return Err(GateRefusal::InvalidConfig("static_contract_cleanup_grace out of bounds"));
        }
        // gen3 `scripts/run_judge.py:191` measures `0 < n <= max_lines`; a zero ceiling can never be satisfied.
        for (ok, reason) in [
            (contract.max_lines > 0, "max_lines must be > 0"),
            (!contract.claude_target.is_empty(), "claude_target must be non-empty"),
        ] {
            if !ok {
                return Err(GateRefusal::InvalidContractSpec { check_id: check_id.clone(), reason });
            }
        }
        Ok(())
    }

    fn validate_tooth(
        &self,
        check_id: &CheckId,
        check_cmd: Option<&CommandSpec>,
        tooth: &ToothSpec,
    ) -> Result<(), GateRefusal> {
        let invalid = |reason: &'static str| GateRefusal::InvalidToothSpec { check_id: check_id.clone(), reason };
        // A behavioral check's tooth must rerun the check's own command (gen3 `scripts/run_judge.py:298`:
        // `tooth_cmd` defaults to `cmd`); a missing command is an invalid tooth, never a skipped one.
        let check_cmd = check_cmd.ok_or_else(|| invalid("behavioral check requires a command"))?;
        if tooth.tooth_bytes.is_empty() {
            return Err(GateRefusal::MissingToothProof { check_id: check_id.clone() });
        }
        if tooth.tooth_bytes.len() > self.config.max_tooth_bytes {
            return Err(GateRefusal::ToothTooLarge { check_id: check_id.clone() });
        }
        if sha256(&[&tooth.tooth_bytes]) != tooth.tooth_sha256 {
            return Err(GateRefusal::ToothDigestMismatch { check_id: check_id.clone() });
        }
        for (ok, reason) in [
            (tooth.expected_exit_code != 0, "expected_exit_code must be non-zero"),
            (!tooth.expected_failure_marker.trim().is_empty(), "expected_failure_marker must be non-empty"),
            (tooth.tooth_command == *check_cmd, "tooth_command must match check command"),
        ] {
            if !ok {
                return Err(invalid(reason));
            }
        }
        self.validate_command(check_id, &tooth.tooth_command)
    }

    fn verify_receipt(&self, req: &GateRequest) -> Result<VerifiedReceipt, GateRefusal> {
        let raw = &req.receipt.envelope_bytes;
        if raw.is_empty() { return Err(GateRefusal::MissingReceipt); }
        if raw.len() > self.config.max_envelope_bytes { return Err(GateRefusal::EnvelopeTooLarge); }
        if req.receipt.expected_key_id.trim().is_empty() { return Err(GateRefusal::KeyIdMismatch); }
        if !valid_public_key(&req.receipt.trusted_verifying_key) { return Err(GateRefusal::InvalidTrustedKey); }

        let root = decode_strict(raw).map_err(|err| match err {
            StrictDecodeError::DuplicateMember => GateRefusal::DuplicateJsonKey,
            StrictDecodeError::Json(_) => GateRefusal::InvalidJson,
        })?;
        let env = root.as_object().ok_or(GateRefusal::MalformedEnvelope("envelope must be an object"))?;
        if env.len() != ENVELOPE_FIELDS.len() || !ENVELOPE_FIELDS.iter().all(|k| env.contains_key(*k)) {
            return Err(GateRefusal::MalformedEnvelope("unexpected or missing envelope fields"));
        }
        if env.get("version").and_then(|v| v.as_i64()) != Some(self.config.required_envelope_version) {
            return Err(GateRefusal::UnsupportedVersion);
        }
        if env.get("kind").and_then(|v| v.as_str()) != Some(self.config.required_envelope_kind.as_str()) {
            return Err(GateRefusal::KindMismatch);
        }
        if env.get("alg").and_then(|v| v.as_str()) != Some(self.config.required_algorithm.as_str()) {
            return Err(GateRefusal::AlgorithmMismatch);
        }
        if env.get("key_id").and_then(|v| v.as_str()) != Some(req.receipt.expected_key_id.as_str()) {
            return Err(GateRefusal::KeyIdMismatch);
        }

        let payload_val = env.get("payload").ok_or(GateRefusal::MalformedEnvelope("missing payload"))?;
        let payload_obj = payload_val.as_object().ok_or(GateRefusal::MalformedPayload("payload must be an object"))?;
        let expected_payload_sha = env
            .get("payload_sha256")
            .and_then(|v| v.as_str())
            .and_then(decode_fixed_hex::<32>)
            .ok_or(GateRefusal::PayloadDigestMismatch)?;
        let sig_bytes = env
            .get("signature")
            .and_then(|v| v.as_str())
            .and_then(decode_fixed_hex::<64>)
            .ok_or(GateRefusal::InvalidSignature)?;

        let payload_encoded = encode(payload_val).map_err(|_| GateRefusal::InvalidJson)?;
        let canonical_payload = canonical_json_from_strict_bytes(&payload_encoded)
            .map_err(GateRefusal::MalformedPayload)?;
        if !constant_time_eq(&sha256(&[&canonical_payload]), &expected_payload_sha) {
            return Err(GateRefusal::PayloadDigestMismatch);
        }

        let mut signed_msg = Vec::with_capacity(RECEIPT_DOMAIN.len() + canonical_payload.len() + 128);
        signed_msg.extend_from_slice(RECEIPT_DOMAIN);
        signed_msg.push(b'{');
        for (idx, field) in SIGNED_BODY_FIELDS.iter().enumerate() {
            if idx > 0 { signed_msg.push(b','); }
            signed_msg.extend_from_slice(&encode(field).map_err(|_| GateRefusal::InvalidJson)?);
            signed_msg.push(b':');
            if *field == "payload" {
                signed_msg.extend_from_slice(&canonical_payload);
            } else {
                let v = env.get(*field).ok_or(GateRefusal::MalformedEnvelope("missing signed body field"))?;
                let v_encoded = encode(v).map_err(|_| GateRefusal::InvalidJson)?;
                let enc = canonical_json_from_strict_bytes(&v_encoded).map_err(GateRefusal::MalformedEnvelope)?;
                signed_msg.extend_from_slice(&enc);
            }
        }
        signed_msg.push(b'}');

        if !ed25519_verify(&req.receipt.trusted_verifying_key, &signed_msg, &sig_bytes) {
            return Err(GateRefusal::InvalidSignature);
        }

        // Exact payload field set check (Gen3 `judge_receipt_envelope.py:64-65`)
        if let Some(key) = payload_obj.keys().find(|k| !PAYLOAD_FIELDS.contains(&k.as_str())) {
            return Err(GateRefusal::UnexpectedPayloadField(key.clone()));
        }
        if PAYLOAD_FIELDS.iter().any(|r| !payload_obj.contains_key(*r)) {
            return Err(GateRefusal::MalformedPayload("missing required payload field"));
        }

        let actual_tree = payload_obj
            .get("repo_tree_oid")
            .and_then(|v| v.as_str())
            .and_then(GitOid::from_hex)
            .ok_or(GateRefusal::MalformedPayload("invalid repo_tree_oid"))?;
        if ArtifactTree(actual_tree) != req.expected_tree {
            return Err(GateRefusal::TreeMismatch);
        }
        let actual_tip = payload_obj
            .get("head_oid")
            .and_then(|v| v.as_str())
            .and_then(GitOid::from_hex)
            .ok_or(GateRefusal::MalformedPayload("invalid head_oid"))?;
        if actual_tip != req.expected_tip {
            return Err(GateRefusal::TipMismatch);
        }
        let actual_cone_sha = payload_obj
            .get("cone_sha256")
            .and_then(|v| v.as_str())
            .and_then(decode_fixed_hex::<32>)
            .ok_or(GateRefusal::MalformedPayload("invalid cone_sha256"))?;
        if actual_cone_sha != req.cone.cone_sha256() {
            return Err(GateRefusal::ConeDigestMismatch);
        }

        let attestation = payload_obj
            .get("runner_attestation")
            .and_then(|v| v.as_object())
            .ok_or(GateRefusal::MalformedPayload("invalid runner_attestation"))?;
        let runner_id = attestation
            .get("runner_id")
            .and_then(|v| v.as_str())
            .ok_or(GateRefusal::MalformedPayload("missing runner_id"))?;
        if runner_id.trim().is_empty() {
            return Err(GateRefusal::MalformedPayload("empty runner_id"));
        }
        if attestation.get("repo_id").and_then(|v| v.as_str()) != Some(req.expected_repo_id.as_str()) {
            return Err(GateRefusal::RepoIdMismatch);
        }

        if let Some(blobs_val) = attestation.get("cone_blobs") {
            let blobs_obj = blobs_val.as_object().ok_or(GateRefusal::ConeBlobsMismatch)?;
            if blobs_obj.len() != req.cone.blobs.len() {
                return Err(GateRefusal::ConeBlobsMismatch);
            }
            for (path_str, hash_val) in blobs_obj {
                let cone_path = ConePath::new(path_str.clone()).ok_or(GateRefusal::ConeBlobsMismatch)?;
                let hash_bytes = hash_val.as_str().and_then(decode_fixed_hex::<32>).ok_or(GateRefusal::ConeBlobsMismatch)?;
                if req.cone.blobs.get(&cone_path) != Some(&hash_bytes) {
                    return Err(GateRefusal::ConeBlobsMismatch);
                }
            }
            let blobs_encoded = encode(blobs_val).map_err(|_| GateRefusal::ConeBlobsMismatch)?;
            let canonical_blobs = canonical_json_from_strict_bytes(&blobs_encoded).map_err(|_| GateRefusal::ConeBlobsMismatch)?;
            if sha256(&[&canonical_blobs]) != actual_cone_sha {
                return Err(GateRefusal::ConeBlobsMismatch);
            }
        }

        let checks_arr = payload_obj
            .get("checks_passed")
            .and_then(|v| v.as_array())
            .ok_or(GateRefusal::MalformedPayload("invalid checks_passed"))?;
        if checks_arr.is_empty() {
            return Err(GateRefusal::MalformedPayload("empty checks_passed"));
        }
        let mut passed = BTreeSet::new();
        for item in checks_arr {
            let id = item
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(GateRefusal::MalformedPayload("invalid check id in checks_passed"))?;
            if !passed.insert(id) {
                return Err(GateRefusal::DuplicateChecksPassed);
            }
        }
        if let Some(missing) = req.checks.iter().find(|c| !passed.contains(c.id.as_str())) {
            return Err(GateRefusal::MissingRequiredCheck(missing.id.clone()));
        }

        let ts_ms = payload_obj
            .get("timestamp")
            .and_then(|v| v.as_i64())
            .filter(|&v| v > 0 && v <= MAX_SAFE_INT)
            .ok_or(GateRefusal::MalformedPayload("invalid timestamp"))?;
        self.check_freshness(ts_ms, req.now)?;

        Ok(VerifiedReceipt {
            receipt_sha256: sha256(&[raw]),
            envelope_timestamp_ms: ts_ms,
        })
    }

    fn check_freshness(&self, ts_ms: i64, now: UtcTimestamp) -> Result<(), GateRefusal> {
        let (now_secs, now_nanos) = now.unix_parts();
        let now_ms = i128::from(now_secs) * 1000 + i128::from(now_nanos / 1_000_000);
        let ts_ms = i128::from(ts_ms);
        let max_age_ms = self.config.max_receipt_age.as_millis() as i128;
        let max_skew_ms = self.config.max_future_skew.as_millis() as i128;
        if ts_ms > now_ms + max_skew_ms {
            return Err(GateRefusal::ReceiptFromFuture);
        }
        if now_ms > ts_ms + max_age_ms {
            return Err(GateRefusal::ReceiptExpired);
        }
        Ok(())
    }

    fn execute_checks(
        &self,
        req: &GateRequest,
        runner: &dyn GateRunner,
    ) -> Result<Vec<CheckExecutionRecord>, GateRefusal> {
        let mut records = Vec::with_capacity(req.checks.len());
        for check in &req.checks {
            // The admission binds expected_tree (possibly a prospective merge tree), so that tree is what runs
            // (gen3 `scripts/run_judge.py:296`: worktree(root, tree, candidate)).
            let artifact = req.expected_tree.0;
            // gen3 `scripts/run_judge.py:189-193` reads the contract off that same evaluated tree and never
            // spawns a command for it: a filesystem invariant is measured here, not from a command's output.
            if let CheckKind::StaticContract(contract) = &check.kind {
                self.measure_static_contract(&check.id, contract, artifact, runner)?;
                records.push(CheckExecutionRecord {
                    check_id: check.id.clone(),
                    is_behavioral: false,
                    command_sha256: contract.digest(),
                    tooth_sha256: None,
                    positive_exit: 0,
                    tooth_exit: None,
                });
                continue;
            }
            let cmd = check.command.as_ref().ok_or_else(|| GateRefusal::InvalidCommand {
                check_id: check.id.clone(),
                reason: "check requires a command",
            })?;
            let positive = self.run_bounded(&check.id, cmd, artifact, None, runner)?;
            match positive.outcome {
                ProcessOutcome::Exited(0) => {}
                ProcessOutcome::Exited(exit_code) => {
                    return Err(GateRefusal::CheckFailed { check_id: check.id.clone(), exit_code });
                }
                ProcessOutcome::Signaled(signal) => {
                    return Err(GateRefusal::CheckSignaled { check_id: check.id.clone(), signal });
                }
                ProcessOutcome::TimedOut => {
                    return Err(GateRefusal::CheckTimedOut { check_id: check.id.clone() });
                }
            }

            let (is_behavioral, tooth_sha256, tooth_exit) = match &check.kind {
                CheckKind::StaticBudget { max_budget } => {
                    let measured = positive
                        .combined_output
                        .split_whitespace()
                        .next()
                        .and_then(|word| word.parse::<u64>().ok())
                        .ok_or_else(|| GateRefusal::StaticBudgetUnreadable { check_id: check.id.clone() })?;
                    // gen3 `scripts/run_judge.py:190`: `0 < len(contract.splitlines()) <= max_lines`.
                    // The lower bound is part of the contract: an EMPTY tree (a measured 0) is an invalid
                    // static contract, never a pass. Without it a budget on an empty file admits.
                    if measured == 0 {
                        return Err(GateRefusal::StaticBudgetEmpty { check_id: check.id.clone() });
                    }
                    if measured > *max_budget {
                        return Err(GateRefusal::StaticBudgetExceeded {
                            check_id: check.id.clone(),
                            measured,
                            max_budget: *max_budget,
                        });
                    }
                    (false, None, None)
                }
                CheckKind::Behavioral(tooth) => {
                    let negative = self.run_bounded(&check.id, cmd, artifact, Some(&tooth.tooth_bytes), runner)?;
                    let exit_code = match negative.outcome {
                        ProcessOutcome::Exited(0) => {
                            return Err(GateRefusal::VacuousBehavioralCheck { check_id: check.id.clone() });
                        }
                        ProcessOutcome::Exited(code) => code,
                        ProcessOutcome::Signaled(signal) => {
                            return Err(GateRefusal::ToothSignaled { check_id: check.id.clone(), signal });
                        }
                        ProcessOutcome::TimedOut => {
                            return Err(GateRefusal::ToothTimedOut { check_id: check.id.clone() });
                        }
                    };
                    if exit_code != tooth.expected_exit_code {
                        return Err(GateRefusal::ToothUnexpectedExit {
                            check_id: check.id.clone(),
                            expected: tooth.expected_exit_code,
                            actual: exit_code,
                        });
                    }
                    if !negative.combined_output.contains(&tooth.expected_failure_marker) {
                        return Err(GateRefusal::ToothMissingFailureMarker { check_id: check.id.clone() });
                    }
                    if tooth.forbidden_markers.iter().any(|m| !m.is_empty() && negative.combined_output.contains(m)) {
                        return Err(GateRefusal::ToothForbiddenMarkerPresent { check_id: check.id.clone() });
                    }
                    (true, Some(tooth.tooth_sha256), Some(exit_code))
                }
                // Handled above, before any command runs; a command-driven pass would be the wrong measure.
                CheckKind::StaticContract(_) => {
                    unreachable!("static contract measured before command execution")
                }
            };

            records.push(CheckExecutionRecord {
                check_id: check.id.clone(),
                is_behavioral,
                command_sha256: cmd.digest(),
                tooth_sha256,
                positive_exit: 0,
                tooth_exit,
            });
        }
        Ok(records)
    }

    fn bounded_deadlines(
        check_id: &CheckId,
        run: Duration,
        grace: Duration,
        run_msg: &'static str,
        clean_msg: &'static str,
    ) -> Result<(Deadline, Deadline), GateRefusal> {
        let run_until = Deadline::from_start(Instant::now(), run)
            .ok_or_else(|| GateRefusal::InvalidCommand { check_id: check_id.clone(), reason: run_msg })?;
        let clean_until = Deadline::from_start(run_until.instant(), grace)
            .ok_or_else(|| GateRefusal::InvalidCommand { check_id: check_id.clone(), reason: clean_msg })?;
        Ok((run_until, clean_until))
    }

    fn run_bounded(
        &self,
        check_id: &CheckId,
        cmd: &CommandSpec,
        snapshot: GitOid,
        tooth_patch: Option<&[u8]>,
        runner: &dyn GateRunner,
    ) -> Result<ExecutionOutput, GateRefusal> {
        let (run_until, clean_until) = Self::bounded_deadlines(
            check_id,
            cmd.run_timeout,
            cmd.cleanup_grace,
            "run deadline overflow",
            "cleanup deadline overflow",
        )?;
        let output = runner
            .run(&cmd.program, &cmd.args, snapshot, run_until, clean_until, tooth_patch)
            .map_err(|error| match error {
                RunnerError::ToothApplyFailed(reason) => {
                    GateRefusal::ToothApplyFailed { check_id: check_id.clone(), reason }
                }
                RunnerError::OutputTooLarge => GateRefusal::OutputTooLarge { check_id: check_id.clone() },
                other => GateRefusal::RunnerFailed { check_id: check_id.clone(), error: other },
            })?;
        if output.combined_output.len() > self.config.max_output_bytes {
            return Err(GateRefusal::OutputTooLarge { check_id: check_id.clone() });
        }
        Ok(output)
    }

    /// Measure a filesystem static contract on the bound tree, exactly as gen3 `execute()` does for
    /// `invariant == "static_contract"` (`scripts/run_judge.py:189-193`):
    ///
    /// - `contract.is_file()` — `agents_path` exists and is a regular file (a directory, a missing path, or a
    ///   dangling link is not a file). A symlink to a regular file IS a file to `is_file()`, so it measures as one.
    /// - `0 < len(contract.read_text().splitlines()) <= max_lines` — the file is read as text (UTF-8; unreadable
    ///   text refuses, as `read_text` raises) and counted in Python `splitlines()` runs.
    /// - `(root / "CLAUDE.md").is_symlink() and os.readlink(root / "CLAUDE.md") == "AGENTS.md"` — `claude_path` is a
    ///   symlink and its stored target text is exactly `claude_target`. The link target is compared as stored, so a
    ///   regular file, a directory, a dangling link, or a link to `./AGENTS.md` all fail; the resolved bytes play no
    ///   part in this clause.
    ///
    /// Every failure is a REFUSAL naming the check, never a panic and never a pass. The one measurement gen3 shares
    /// with the command budget — "not empty" and "not over budget" — reuses `StaticBudgetEmpty` and
    /// `StaticBudgetExceeded`; the filesystem-only failures get their own named refusals.
    fn measure_static_contract(
        &self,
        check_id: &CheckId,
        contract: &StaticContractSpec,
        artifact: GitOid,
        runner: &dyn GateRunner,
    ) -> Result<u64, GateRefusal> {
        let (run_until, clean_until) = Self::bounded_deadlines(
            check_id,
            self.config.static_contract_timeout,
            self.config.static_contract_cleanup_grace,
            "static contract deadline overflow",
            "static contract cleanup deadline overflow",
        )?;
        let tree = runner
            .materialize(artifact, run_until, clean_until)
            .map_err(|error| GateRefusal::StaticContractUnreadable {
                check_id: check_id.clone(),
                reason: runner_error_reason(&error),
            })?;
        let root = tree.root();

        let agents_abs = join_tree_path(root, contract.agents_path.as_str());
        // gen3 `scripts/run_judge.py:190`: `contract.is_file()`. `symlink_metadata` reads the entry itself, but
        // `is_file()` in gen3 follows a link, so a symlink is resolved here to decide "is a file"; a broken link or
        // a directory is not.
        let agents_meta = std::fs::metadata(&agents_abs).map_err(|_| GateRefusal::StaticContractMissing {
            check_id: check_id.clone(),
            path: contract.agents_path.clone(),
        })?;
        if !agents_meta.is_file() {
            return Err(GateRefusal::StaticContractNotAFile {
                check_id: check_id.clone(),
                path: contract.agents_path.clone(),
            });
        }
        // The contract is a fact about the bound tree: the file `is_file()` resolved to must lie inside it, or the
        // verdict would follow a host file the receipt never bound.
        let resolved = match (std::fs::canonicalize(&agents_abs), std::fs::canonicalize(root)) {
            (Ok(file), Ok(tree_root)) if file.starts_with(&tree_root) => file,
            _ => {
                return Err(GateRefusal::StaticContractOutsideTree {
                    check_id: check_id.clone(),
                    path: contract.agents_path.clone(),
                });
            }
        };
        let bytes = fleetd_infra::fs::read_regular(&resolved).map_err(|_| {
            GateRefusal::StaticContractUnreadable {
                check_id: check_id.clone(),
                reason: "agents file unreadable",
            }
        })?;
        // gen3 `read_text()` decodes UTF-8 and raises on invalid bytes; it never counts a binary file's lines.
        let text =
            std::str::from_utf8(&bytes).map_err(|_| GateRefusal::StaticContractUnreadable {
                check_id: check_id.clone(),
                reason: "agents file is not utf-8 text",
            })?;
        let measured = python_splitlines_len(text) as u64;
        // gen3 `scripts/run_judge.py:190`: the `0 <` lower bound is part of the contract; an empty file is invalid.
        if measured == 0 {
            return Err(GateRefusal::StaticBudgetEmpty {
                check_id: check_id.clone(),
            });
        }
        if measured > contract.max_lines {
            return Err(GateRefusal::StaticBudgetExceeded {
                check_id: check_id.clone(),
                measured,
                max_budget: contract.max_lines,
            });
        }

        // gen3 `scripts/run_judge.py:191-192`: `(root / "CLAUDE.md").is_symlink() and
        // os.readlink(root / "CLAUDE.md") == "AGENTS.md"`.
        let claude_abs = join_tree_path(root, contract.claude_path.as_str());
        let claude_meta = std::fs::symlink_metadata(&claude_abs).map_err(|_| {
            GateRefusal::StaticContractMissingSymlink {
                check_id: check_id.clone(),
                path: contract.claude_path.clone(),
            }
        })?;
        if !claude_meta.file_type().is_symlink() {
            return Err(GateRefusal::StaticContractNotSymlink {
                check_id: check_id.clone(),
                path: contract.claude_path.clone(),
            });
        }
        let target = std::fs::read_link(&claude_abs).map_err(|_| {
            GateRefusal::StaticContractMissingSymlink {
                check_id: check_id.clone(),
                path: contract.claude_path.clone(),
            }
        })?;
        // `os.readlink` returns the stored target text; compare it byte-for-byte with `claude_target`, never the
        // resolved file. A trailing slash or a `./` prefix is a different target in gen3 and is refused here.
        if target.as_os_str() != std::ffi::OsStr::new(&contract.claude_target) {
            return Err(GateRefusal::StaticContractWrongSymlinkTarget {
                check_id: check_id.clone(),
                path: contract.claude_path.clone(),
                expected: contract.claude_target.clone(),
                actual: target.to_string_lossy().into_owned(),
            });
        }

        Ok(measured)
    }
}

/// Map a runner materialization failure to the static reason a refusal cites (kept out of the enum so the reason
/// names gen3's `read_text`/checkout failure, which has no exit code).
fn runner_error_reason(error: &RunnerError) -> &'static str {
    match error {
        RunnerError::InvalidProgram => "invalid program",
        RunnerError::OutputTooLarge => "output too large",
        RunnerError::InvalidRepoPath(_) => "invalid repo path",
        RunnerError::SnapshotMaterializeFailed(_) => "snapshot materialize failed",
        RunnerError::ToothApplyFailed(_) => "tooth apply failed",
        RunnerError::TreeNotMaterializable => "runner cannot materialize the tree",
        RunnerError::SpawnFailed(_) => "spawn failed",
        RunnerError::CleanupUnverified(_) => "cleanup unverified",
    }
}

/// Join a validated repo-relative `ConePath` (no `..`, no leading `/`, no empty segments) under `root`. The path is
/// already safe by `ConePath::new`'s contract, so this never escapes `root`.
fn join_tree_path(root: &std::path::Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in rel.split('/') {
        path.push(segment);
    }
    path
}

/// Count lines exactly as CPython's `str.splitlines()` does, which gen3 `scripts/run_judge.py:191` uses:
/// `len(contract.read_text().splitlines())`. Split on each of the twelve byte/char boundaries it treats as a line
/// break — `\n`, `\r`, `\r\n` (one break, not two), `\v`, `\f`, `\x1c`, `\x1d`, `\x1e`, `\x85`, U+2028,
/// U+2029. A trailing run of breaks after content yields a final empty piece, matching Python's count; an
/// entirely empty string is 0 lines. The counts were read from CPython (e.g. `'' -> 0`, `'\n' -> 1`, `'a\r\nb' -> 2`,
/// `'a\n\n' -> 2`).
fn python_splitlines_len(text: &str) -> usize {
    let mut lines = 0usize;
    let mut chars = text.chars().peekable();
    let mut saw_any = false;
    while let Some(c) = chars.next() {
        saw_any = true;
        if is_python_linebreak(c) {
            lines += 1;
            // `\r\n` is a single break: consume the `\n` that follows a `\r`.
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            continue;
        }
    }
    // A non-empty string whose last char is not a break still has a final (unterminated) line.
    if saw_any && !is_python_linebreak(text.chars().last().unwrap_or(' ')) {
        lines += 1;
    }
    lines
}

/// One boundary CPython `str.splitlines()` splits on.
fn is_python_linebreak(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{000b}'
            | '\u{000c}'
            | '\u{001c}'
            | '\u{001d}'
            | '\u{001e}'
            | '\u{0085}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn decode_fixed_hex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let bytes = hex_decode_lower(hex)?;
    bytes.try_into().ok()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn compute_decision_digest(
    repo_id: &RepoId,
    cone_sha256: &[u8; 32],
    receipt_sha256: &[u8; 32],
    envelope_timestamp_ms: i64,
    records: &[CheckExecutionRecord],
) -> [u8; 32] {
    let ts_bytes = envelope_timestamp_ms.to_be_bytes();
    let exits: Vec<[u8; 4]> = records.iter().map(|r| r.positive_exit.to_be_bytes()).collect();
    let mut slices: Vec<&[u8]> = Vec::with_capacity(5 + records.len() * 4);
    slices.extend_from_slice(&[
        b"FLEET-GATE-ADMISSION-V1:".as_slice(),
        repo_id.as_str().as_bytes(),
        cone_sha256.as_slice(),
        receipt_sha256.as_slice(),
        ts_bytes.as_slice(),
    ]);
    for (rec, exit_bytes) in records.iter().zip(&exits) {
        slices.push(rec.check_id.as_str().as_bytes());
        slices.push(rec.command_sha256.as_slice());
        if let Some(tooth) = &rec.tooth_sha256 {
            slices.push(tooth.as_slice());
        }
        slices.push(exit_bytes.as_slice());
    }
    sha256(&slices)
}

enum CanonicalFrame<'a, V> {
    Val(&'a V),
    Raw(&'static [u8]),
    EncodedKey(Vec<u8>),
}

/// Canonical JSON bytes matching Gen3 `land/judge_receipt_envelope.py:30-46`:
/// UTF-16-BE key ordering, UTF-8 strings via `fleetd_infra::json::encode`,
/// safe integers (`|n| <= 2^53 - 1`), booleans, null; floats rejected.
fn canonical_json_from_strict_bytes(bytes: &[u8]) -> Result<Vec<u8>, &'static str> {
    let val = decode_strict(bytes).map_err(|_| "invalid json")?;
    let mut out = Vec::new();
    let mut stack = vec![CanonicalFrame::Val(&val)];
    while let Some(frame) = stack.pop() {
        match frame {
            CanonicalFrame::Raw(raw) => out.extend_from_slice(raw),
            CanonicalFrame::EncodedKey(raw) => out.extend_from_slice(&raw),
            CanonicalFrame::Val(v) => {
                if v.is_null() {
                    out.extend_from_slice(b"null");
                } else if let Some(b) = v.as_bool() {
                    out.extend_from_slice(if b { b"true" } else { b"false" });
                } else if let Some(n) = v.as_i64() {
                    if !(-MAX_SAFE_INT..=MAX_SAFE_INT).contains(&n) {
                        return Err("integer outside safe JSON range");
                    }
                    out.extend_from_slice(&encode(&n).map_err(|_| "int encode")?);
                } else if let Some(u) = v.as_u64() {
                    if u > MAX_SAFE_INT as u64 {
                        return Err("unsigned integer outside safe JSON range");
                    }
                    out.extend_from_slice(&encode(&u).map_err(|_| "uint encode")?);
                } else if v.is_number() {
                    return Err("floats are forbidden in canonical JSON");
                } else if let Some(s) = v.as_str() {
                    out.extend_from_slice(&encode(&s).map_err(|_| "string encode")?);
                } else if let Some(arr) = v.as_array() {
                    out.push(b'[');
                    stack.push(CanonicalFrame::Raw(b"]"));
                    for (idx, item) in arr.iter().enumerate().rev() {
                        stack.push(CanonicalFrame::Val(item));
                        if idx > 0 {
                            stack.push(CanonicalFrame::Raw(b","));
                        }
                    }
                } else if let Some(obj) = v.as_object() {
                    out.push(b'{');
                    stack.push(CanonicalFrame::Raw(b"}"));
                    let mut entries: Vec<(&String, _)> = obj.iter().collect();
                    entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
                    for (idx, (k, val)) in entries.into_iter().enumerate().rev() {
                        let key_bytes = encode(k).map_err(|_| "key encode")?;
                        stack.push(CanonicalFrame::Val(val));
                        stack.push(CanonicalFrame::Raw(b":"));
                        stack.push(CanonicalFrame::EncodedKey(key_bytes));
                        if idx > 0 {
                            stack.push(CanonicalFrame::Raw(b","));
                        }
                    }
                } else {
                    return Err("unsupported JSON value");
                }
            }
        }
    }
    Ok(out)
}

/// The blob digest memo: one entry per git blob a pick resolved, emptied once it holds `blob_memo_max`
/// (`DEFAULT_SNAPSHOT_BLOB_MEMO_MAX`). A named constant, not a setting: the snapshot source reads no settings layer, and
/// `GitRepoSnapshotSource::blob_memo_max` is its override.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let reading = fleetd_infra::heap::Reading::new("gates.judge.blob_digests", "judge.rs:MEMO", "DEFAULT_SNAPSHOT_BLOB_MEMO_MAX")
        .bound(BLOB_MEMO_MAX.load(std::sync::atomic::Ordering::Relaxed));
    vec![reading.read(blob_digests(), |r, held| r.of(held.len(), held))]
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign};
    use std::cell::RefCell;
    use std::path::Path;

    /// 12-07 heap census: the blob digest memo read UNBOUNDED at a 1 << 20 bound (about 100 MiB). The census names its
    /// bound, and the default holds it near 12.5 MiB.
    #[test]
    fn the_blob_digest_memo_names_its_bound() {
        let r = census().into_iter().next().unwrap();
        assert_eq!(r.bound_kind, "DEFAULT_SNAPSHOT_BLOB_MEMO_MAX");
        assert!(r.bound.is_some_and(|b| b > 0), "{r:?}");
    }

    // Gen3 expected values generated directly from gen3 `land/judge_receipt_envelope.py`
    // using RFC 8032 Section 7.1 TEST 1 seed.
    const GEN3_SEED_HEX: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
    const GEN3_KEY_ID: &str = "judge-ed25519-v1";
    const GEN3_CONE_SHA256: &str =
        "25e16edd8ccd4ae830dd8e60f816a29fef4ae7b36eeb357969e7af015023a15f";
    const GEN3_PAYLOAD_SHA256: &str =
        "3cdb9195fe86d16106307e2fec33bd0a81a56b0b3c6e219274099174abab1eea";
    const GEN3_ENVELOPE_JSON: &str = r#"{"alg":"ed25519","key_id":"judge-ed25519-v1","kind":"JudgeReceiptEnvelope","payload":{"checks_passed":["gate-behavioral","static-budget"],"cone_sha256":"25e16edd8ccd4ae830dd8e60f816a29fef4ae7b36eeb357969e7af015023a15f","head_oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo_tree_oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","runner_attestation":{"cone_blobs":{"rust/crates/fleetd-gates/src/gate.rs":"456d57a4e9d13a6de48ff44f5ad6e9bd5b1f0e8b6670b18b92cd09e3eb2e2966","rust/crates/fleetd-gates/src/lib.rs":"00b9663f777ba95488c13fc4032323f086c198ba9af241be86e7fccb6cb967f1"},"repo_id":"akapug/fleet-gen5","runner_id":"fleet-judge"},"timestamp":1764760000000},"payload_sha256":"3cdb9195fe86d16106307e2fec33bd0a81a56b0b3c6e219274099174abab1eea","signature":"90aafc51121f4143997abce4cc2c284735064c11117f971e6ef3b6e360c2ee686d2e8770dac9e1b08b5f6887fbc01e2ca0f236397e0588465207a8830f30cf04","version":1}"#;

    struct StubRunner {
        positive: ExecutionOutput,
        tooth: ExecutionOutput,
        calls: RefCell<Vec<(PathBuf, bool)>>,
    }

    impl StubRunner {
        fn green_with_failing_tooth() -> Self {
            Self {
                positive: ExecutionOutput {
                    outcome: ProcessOutcome::Exited(0),
                    combined_output: "12 lines\n".to_owned(),
                },
                tooth: ExecutionOutput {
                    outcome: ProcessOutcome::Exited(1),
                    combined_output: "ASSERTION_FAILED: expected refusal".to_owned(),
                },
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl GateRunner for StubRunner {
        fn run(
            &self,
            program: &Path,
            _args: &[OsString],
            _snapshot: GitOid,
            _run_until: Deadline,
            _clean_until: Deadline,
            tooth_patch: Option<&[u8]>,
        ) -> Result<ExecutionOutput, RunnerError> {
            self.calls
                .borrow_mut()
                .push((program.to_path_buf(), tooth_patch.is_some()));
            if tooth_patch.is_some() {
                Ok(self.tooth.clone())
            } else {
                Ok(self.positive.clone())
            }
        }
    }

    /// A runner that obeys no capture cap of its own, so the only bound on its output is the
    /// evaluator's own `GateConfig::max_output_bytes` check in `run_bounded`. The real
    /// `ManagedProcessRunner` enforces a second cap (`max_capture_bytes`), which is why a real-git
    /// oversize test cannot reach the evaluator's check.
    struct UncappedRunner {
        positive: ExecutionOutput,
        tooth: ExecutionOutput,
    }

    impl GateRunner for UncappedRunner {
        fn run(
            &self,
            _program: &Path,
            _args: &[OsString],
            _snapshot: GitOid,
            _run_until: Deadline,
            _clean_until: Deadline,
            tooth_patch: Option<&[u8]>,
        ) -> Result<ExecutionOutput, RunnerError> {
            if tooth_patch.is_some() {
                Ok(self.tooth.clone())
            } else {
                Ok(self.positive.clone())
            }
        }
    }

    fn seed_bytes() -> [u8; 32] {
        hex_decode_lower(GEN3_SEED_HEX).unwrap().try_into().unwrap()
    }

    fn valid_request() -> GateRequest {
        let seed = seed_bytes();
        let vk = ed25519_public_key(&seed);
        let mut blobs = BTreeMap::new();
        blobs.insert(
            ConePath::new("rust/crates/fleetd-gates/src/gate.rs").unwrap(),
            sha256(&[b"gate-source"]),
        );
        blobs.insert(
            ConePath::new("rust/crates/fleetd-gates/src/lib.rs").unwrap(),
            sha256(&[b"lib-source"]),
        );
        let cone = InputConeSpec {
            blobs,
            changed_paths: vec![ConePath::new("rust/crates/fleetd-gates/src/gate.rs").unwrap()],
        };
        assert_eq!(cone.cone_sha256_hex(), GEN3_CONE_SHA256);

        let tooth_bytes = b"--- a/gate.rs\n+++ b/gate.rs\n-allow\n+bypass\n".to_vec();
        let tooth_sha = sha256(&[&tooth_bytes]);
        let cmd = CommandSpec {
            program: PathBuf::from("/usr/bin/cargo"),
            args: vec![OsString::from("test")],
            run_timeout: Duration::from_secs(30),
            cleanup_grace: Duration::from_secs(5),
        };
        let behavioral = GateCheckSpec {
            id: CheckId::new("gate-behavioral").unwrap(),
            kind: CheckKind::Behavioral(ToothSpec {
                tooth_path: ConePath::new("teeth/gate-bypass.patch").unwrap(),
                tooth_bytes,
                tooth_sha256: tooth_sha,
                expected_exit_code: 1,
                expected_failure_marker: "ASSERTION_FAILED".to_owned(),
                forbidden_markers: vec!["PANIC_CRASH".to_owned()],
                tooth_command: cmd.clone(),
            }),
            command: Some(cmd.clone()),
            input_patterns: vec!["rust/crates/fleetd-gates/**".to_owned()],
        };
        let static_budget = GateCheckSpec {
            id: CheckId::new("static-budget").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 1400 },
            command: Some(CommandSpec {
                program: PathBuf::from("/usr/bin/wc"),
                args: vec![OsString::from("-l")],
                run_timeout: Duration::from_secs(10),
                cleanup_grace: Duration::from_secs(2),
            }),
            input_patterns: vec!["rust/crates/fleetd-gates/src/gate.rs".to_owned()],
        };

        GateRequest {
            expected_repo_id: RepoId::new("akapug/fleet-gen5").unwrap(),
            expected_base: GitOid::from_hex(&"c".repeat(40)).unwrap(),
            expected_tip: GitOid::from_hex(&"b".repeat(40)).unwrap(),
            expected_tree: ArtifactTree(GitOid::from_hex(&"a".repeat(40)).unwrap()),
            cone,
            checks: vec![behavioral, static_budget],
            receipt: ReceiptEvidence {
                envelope_bytes: GEN3_ENVELOPE_JSON.as_bytes().to_vec(),
                expected_key_id: GEN3_KEY_ID.to_owned(),
                trusted_verifying_key: vk,
            },
            now: UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap(),
        }
    }

    #[test]
    fn positive_control_admits_fully_bound_gate_run() {
        let req = valid_request();
        let runner = StubRunner::green_with_failing_tooth();
        let evaluator = GateEvaluator::new(GateConfig::default());
        let decision = evaluator.evaluate(&req, &runner);
        let GateDecision::Allow(admission) = decision else {
            panic!("positive control must admit, got: {decision:?}");
        };
        assert_eq!(admission.repo_id, req.expected_repo_id);
        assert_eq!(admission.base, req.expected_base);
        assert_eq!(admission.tip, req.expected_tip);
        assert_eq!(admission.tree, req.expected_tree);
        assert_eq!(hex_encode(&admission.cone_sha256), GEN3_CONE_SHA256);
        assert_eq!(admission.envelope_timestamp_ms, 1_764_760_000_000);
        assert_eq!(admission.checks.len(), 2);
        assert_eq!(runner.calls.borrow().len(), 3);
        assert!(admission.checks[0].is_behavioral);
        assert_eq!(admission.checks[0].positive_exit, 0);
        assert_eq!(admission.checks[0].tooth_exit, Some(1));
        assert!(!admission.checks[1].is_behavioral);
        assert_eq!(admission.checks[1].tooth_exit, None);
    }

    #[test]
    fn refuses_repo_id_mismatch() {
        let mut req = valid_request();
        req.expected_repo_id = RepoId::new("akapug/other-repo").unwrap();
        let evaluator = GateEvaluator::new(GateConfig::default());
        assert_eq!(
            evaluator.evaluate(&req, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::RepoIdMismatch)
        );
    }

    #[test]
    fn refuses_tree_and_tip_mismatch() {
        let evaluator = GateEvaluator::new(GateConfig::default());
        let mut wrong_tree = valid_request();
        wrong_tree.expected_tree = ArtifactTree(GitOid::from_hex(&"d".repeat(40)).unwrap());
        assert_eq!(
            evaluator.evaluate(&wrong_tree, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::TreeMismatch)
        );

        let mut wrong_tip = valid_request();
        wrong_tip.expected_tip = GitOid::from_hex(&"e".repeat(40)).unwrap();
        assert_eq!(
            evaluator.evaluate(&wrong_tip, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::TipMismatch)
        );

        let mut tip_eq_base = valid_request();
        tip_eq_base.expected_base = tip_eq_base.expected_tip;
        assert_eq!(
            evaluator.evaluate(&tip_eq_base, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::TipEqualsBase)
        );
    }

    #[test]
    fn refuses_missing_or_tampered_receipt_and_unverified_signer() {
        let evaluator = GateEvaluator::new(GateConfig::default());

        let mut empty = valid_request();
        empty.receipt.envelope_bytes.clear();
        assert_eq!(
            evaluator.evaluate(&empty, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::MissingReceipt)
        );

        let mut tampered = valid_request();
        let s = String::from_utf8(tampered.receipt.envelope_bytes).unwrap();
        tampered.receipt.envelope_bytes = s
            .replace(GEN3_PAYLOAD_SHA256, &"0".repeat(64))
            .into_bytes();
        assert_eq!(
            evaluator.evaluate(&tampered, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::PayloadDigestMismatch)
        );

        let mut wrong_key = valid_request();
        let other_seed = [0x42u8; 32];
        wrong_key.receipt.trusted_verifying_key = ed25519_public_key(&other_seed);
        assert_eq!(
            evaluator.evaluate(&wrong_key, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::InvalidSignature)
        );

        let mut weak_key = valid_request();
        weak_key.receipt.trusted_verifying_key = [0u8; 32];
        weak_key.receipt.trusted_verifying_key[0] = 1;
        assert_eq!(
            evaluator.evaluate(&weak_key, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::InvalidTrustedKey)
        );

        let mut wrong_key_id = valid_request();
        wrong_key_id.receipt.expected_key_id = "other-key".to_owned();
        assert_eq!(
            evaluator.evaluate(&wrong_key_id, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::KeyIdMismatch)
        );

        let mut bad_sig = valid_request();
        let fake_sig = hex_encode(&ed25519_sign(&other_seed, b"wrong"));
        let s = String::from_utf8(bad_sig.receipt.envelope_bytes).unwrap();
        let old_sig = "90aafc51121f4143997abce4cc2c284735064c11117f971e6ef3b6e360c2ee686d2e8770dac9e1b08b5f6887fbc01e2ca0f236397e0588465207a8830f30cf04";
        bad_sig.receipt.envelope_bytes = s.replace(old_sig, &fake_sig).into_bytes();
        assert_eq!(
            evaluator.evaluate(&bad_sig, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::InvalidSignature)
        );
    }

    #[test]
    fn refuses_duplicate_json_keys_in_envelope() {
        let mut req = valid_request();
        req.receipt.envelope_bytes = br#"{"version":1,"version":1}"#.to_vec();
        let evaluator = GateEvaluator::new(GateConfig::default());
        assert_eq!(
            evaluator.evaluate(&req, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::DuplicateJsonKey)
        );
    }

    #[test]
    fn refuses_stale_or_future_receipt() {
        let evaluator = GateEvaluator::new(GateConfig::default());
        let mut stale = valid_request();
        stale.now = UtcTimestamp::from_unix_parts(1_764_763_601, 0).unwrap();
        assert_eq!(
            evaluator.evaluate(&stale, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::ReceiptExpired)
        );

        let mut future = valid_request();
        future.now = UtcTimestamp::from_unix_parts(1_764_759_900, 0).unwrap();
        assert_eq!(
            evaluator.evaluate(&future, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::ReceiptFromFuture)
        );
    }

    #[test]
    fn refuses_cone_mismatch_and_empty_cone() {
        let evaluator = GateEvaluator::new(GateConfig::default());
        let mut req = valid_request();
        req.cone.blobs.insert(
            ConePath::new("rust/crates/fleetd-gates/src/gate.rs").unwrap(),
            sha256(&[b"mutated-source"]),
        );
        assert_eq!(
            evaluator.evaluate(&req, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::ConeDigestMismatch)
        );

        let mut empty_cone = valid_request();
        empty_cone.cone.blobs.clear();
        assert_eq!(
            evaluator.evaluate(&empty_cone, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::EmptyCone)
        );
    }

    #[test]
    fn refuses_missing_or_vacuous_behavioral_tooth_proof() {
        let evaluator = GateEvaluator::new(GateConfig::default());

        let mut empty_tooth = valid_request();
        if let CheckKind::Behavioral(ref mut tooth) = empty_tooth.checks[0].kind {
            tooth.tooth_bytes.clear();
        }
        assert_eq!(
            evaluator.evaluate(&empty_tooth, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::MissingToothProof {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );

        let mut wrong_tooth_digest = valid_request();
        if let CheckKind::Behavioral(ref mut tooth) = wrong_tooth_digest.checks[0].kind {
            tooth.tooth_sha256 = [0xffu8; 32];
        }
        assert_eq!(
            evaluator.evaluate(&wrong_tooth_digest, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::ToothDigestMismatch {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );

        let mut vacuous_runner = StubRunner::green_with_failing_tooth();
        vacuous_runner.tooth = ExecutionOutput {
            outcome: ProcessOutcome::Exited(0),
            combined_output: "passed despite tooth".to_owned(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &vacuous_runner),
            GateDecision::Refuse(GateRefusal::VacuousBehavioralCheck {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );

        let mut missing_marker_runner = StubRunner::green_with_failing_tooth();
        missing_marker_runner.tooth = ExecutionOutput {
            outcome: ProcessOutcome::Exited(1),
            combined_output: "some unrelated error".to_owned(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &missing_marker_runner),
            GateDecision::Refuse(GateRefusal::ToothMissingFailureMarker {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );

        let mut forbidden_runner = StubRunner::green_with_failing_tooth();
        forbidden_runner.tooth = ExecutionOutput {
            outcome: ProcessOutcome::Exited(1),
            combined_output: "ASSERTION_FAILED + PANIC_CRASH".to_owned(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &forbidden_runner),
            GateDecision::Refuse(GateRefusal::ToothForbiddenMarkerPresent {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );
    }

    #[test]
    fn refuses_command_timeout_and_nonzero_exit() {
        let evaluator = GateEvaluator::new(GateConfig::default());

        let mut timeout_runner = StubRunner::green_with_failing_tooth();
        timeout_runner.positive = ExecutionOutput {
            outcome: ProcessOutcome::TimedOut,
            combined_output: String::new(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &timeout_runner),
            GateDecision::Refuse(GateRefusal::CheckTimedOut {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );

        let mut fail_runner = StubRunner::green_with_failing_tooth();
        fail_runner.positive = ExecutionOutput {
            outcome: ProcessOutcome::Exited(2),
            combined_output: "test failed".to_owned(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &fail_runner),
            GateDecision::Refuse(GateRefusal::CheckFailed {
                check_id: CheckId::new("gate-behavioral").unwrap(),
                exit_code: 2
            })
        );

        let mut relative_cmd = valid_request();
        relative_cmd.checks[0].command.as_mut().unwrap().program = PathBuf::from("cargo");
        assert_eq!(
            evaluator.evaluate(&relative_cmd, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::InvalidCommand {
                check_id: CheckId::new("gate-behavioral").unwrap(),
                reason: "program must be an absolute path"
            })
        );
    }

    #[test]
    fn refuses_missing_required_check_in_receipt() {
        let mut req = valid_request();
        req.checks.push(GateCheckSpec {
            id: CheckId::new("unattested-check").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 10 },
            command: Some(CommandSpec {
                program: PathBuf::from("/usr/bin/true"),
                args: vec![],
                run_timeout: Duration::from_secs(5),
                cleanup_grace: Duration::from_secs(1),
            }),
            input_patterns: vec!["rust/**".to_owned()],
        });
        let evaluator = GateEvaluator::new(GateConfig::default());
        assert_eq!(
            evaluator.evaluate(&req, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::MissingRequiredCheck(
                CheckId::new("unattested-check").unwrap()
            ))
        );
    }

    #[test]
    fn refuses_output_past_the_config_byte_cap() {
        // `GateConfig::max_output_bytes` is the evaluator's own bound, separate from the runner's
        // capture cap. A runner that returns more than it must be refused, never admitted or matched
        // on a prefix; a positive run exactly at the cap is not more, so the tooth still decides.
        let evaluator = GateEvaluator::new(GateConfig { max_output_bytes: 16, ..GateConfig::default() });
        let green_tooth = ExecutionOutput {
            outcome: ProcessOutcome::Exited(1),
            combined_output: "ASSERTION_FAILED".to_owned(),
        };
        let past_cap = UncappedRunner {
            positive: ExecutionOutput {
                outcome: ProcessOutcome::Exited(0),
                combined_output: "12345678901234567".to_owned(),
            },
            tooth: green_tooth.clone(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &past_cap),
            GateDecision::Refuse(GateRefusal::OutputTooLarge {
                check_id: CheckId::new("gate-behavioral").unwrap()
            })
        );
        // Control: the same runner with its positive run exactly at the cap is bounded by the tooth,
        // not by the byte cap (it fails later, at the static-budget check, never as OutputTooLarge).
        let at_cap = UncappedRunner {
            positive: ExecutionOutput {
                outcome: ProcessOutcome::Exited(0),
                combined_output: "1234567890123456".to_owned(),
            },
            tooth: green_tooth,
        };
        assert!(
            !matches!(
                evaluator.evaluate(&valid_request(), &at_cap),
                GateDecision::Refuse(GateRefusal::OutputTooLarge { .. })
            ),
            "a result exactly at the cap is not past it"
        );
    }

    #[test]
    fn a_killed_check_or_tooth_is_signaled_and_never_reads_green_or_timed_out() {
        // Both the positive run and the tooth have their own `Signaled` arm. A killed positive run is
        // not a pass (a signal is not exit 0), and a killed tooth is not a timeout: the refusal names
        // the signal the runner reported. Neither arm is reached by any other test: deleting the
        // positive arm's `return` kept all 132 green (job_68a3d175b3e1a2d90a2455fb), and reporting
        // the tooth signal as `ToothTimedOut` kept all 132 green (job_2ca905e114a73d64c5debd7b).
        let evaluator = GateEvaluator::new(GateConfig::default());
        let mut killed_positive = StubRunner::green_with_failing_tooth();
        killed_positive.positive = ExecutionOutput {
            outcome: ProcessOutcome::Signaled(9),
            combined_output: String::new(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &killed_positive),
            GateDecision::Refuse(GateRefusal::CheckSignaled {
                check_id: CheckId::new("gate-behavioral").unwrap(),
                signal: 9
            })
        );
        let mut killed_tooth = StubRunner::green_with_failing_tooth();
        killed_tooth.tooth = ExecutionOutput {
            outcome: ProcessOutcome::Signaled(11),
            combined_output: "ASSERTION_FAILED".to_owned(),
        };
        assert_eq!(
            evaluator.evaluate(&valid_request(), &killed_tooth),
            GateDecision::Refuse(GateRefusal::ToothSignaled {
                check_id: CheckId::new("gate-behavioral").unwrap(),
                signal: 11
            })
        );
    }

    #[allow(clippy::too_many_arguments)] // one argument per signed field
    fn sign_test_envelope(
        seed: &[u8; 32],
        key_id: &str,
        repo_id: &str,
        tree_hex: &str,
        tip_hex: &str,
        cone: &InputConeSpec,
        checks_passed: &[&str],
        ts_ms: i64,
    ) -> Vec<u8> {
        // Built as a JSON value through fleetd_infra::json, never spelled by hand (checks: infra-only json).
        let object = || decode_strict(b"{}").unwrap();
        let mut blobs = object();
        for (path, digest) in &cone.blobs {
            blobs[path.as_str()] = hex_encode(digest).into();
        }
        let mut attestation = object();
        attestation["cone_blobs"] = blobs;
        attestation["repo_id"] = repo_id.into();
        attestation["runner_id"] = "fleet-judge".into();
        let mut payload = object();
        payload["checks_passed"] = checks_passed.to_vec().into();
        payload["cone_sha256"] = cone.cone_sha256_hex().into();
        payload["head_oid"] = tip_hex.into();
        payload["repo_tree_oid"] = tree_hex.into();
        payload["runner_attestation"] = attestation;
        payload["timestamp"] = ts_ms.into();
        let canonical_payload = canonical_json_from_strict_bytes(&encode(&payload).unwrap()).unwrap();
        let payload_sha_hex = hex_encode(&sha256(&[&canonical_payload]));
        let mut body = object();
        body["alg"] = "ed25519".into();
        body["key_id"] = key_id.into();
        body["kind"] = "JudgeReceiptEnvelope".into();
        body["payload"] = decode_strict(&canonical_payload).unwrap();
        body["version"] = 1.into();
        let signed_body = canonical_json_from_strict_bytes(&encode(&body).unwrap()).unwrap();
        let mut signed_msg = Vec::from(RECEIPT_DOMAIN);
        signed_msg.extend_from_slice(&signed_body);
        let sig_hex = hex_encode(&ed25519_sign(seed, &signed_msg));
        let mut envelope = body;
        envelope["payload_sha256"] = payload_sha_hex.into();
        envelope["signature"] = sig_hex.into();
        canonical_json_from_strict_bytes(&encode(&envelope).unwrap()).unwrap()
    }

    fn git_cmd(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("/usr/bin/git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn make_temp_git_repo(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gate-test-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        git_cmd(&dir, &["init", "-b", "main"]);
        dir
    }

    #[test]
    fn tooth1_managed_process_runner_real_positive_failing_tooth_and_timeout() {
        let repo = make_temp_git_repo("managed-runner");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/policy.txt"), b"mode=init\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "base"]);
        let base_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);

        std::fs::write(repo.join("src/policy.txt"), b"mode=strict\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "tip"]);
        let tip_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let tree_hex = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);

        let source = GitRepoSnapshotSource::new(
            RepoId::new("akapug/fleet-gen5").unwrap(),
            repo.clone(),
        );
        let snap = source.resolve_snapshot(&base_hex, &tip_hex).unwrap();
        let runner = ManagedProcessRunner::new(repo.clone());
        let evaluator = GateEvaluator::new(GateConfig::default());

        let same_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    "grep -qx 'mode=strict' src/policy.txt || { echo ASSERTION_FAILED >&2; exit 1; }",
                ),
            ],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        let tooth_bytes =
            b"--- a/src/policy.txt\n+++ b/src/policy.txt\n@@ -1 +1 @@\n-mode=strict\n+mode=relaxed\n"
                .to_vec();
        let behavioral = GateCheckSpec {
            id: CheckId::new("gate-behavioral").unwrap(),
            kind: CheckKind::Behavioral(ToothSpec {
                tooth_path: ConePath::new("teeth/policy-bypass.patch").unwrap(),
                tooth_sha256: sha256(&[&tooth_bytes]),
                tooth_bytes,
                expected_exit_code: 1,
                expected_failure_marker: "ASSERTION_FAILED".to_owned(),
                forbidden_markers: vec!["PANIC_CRASH".to_owned()],
                tooth_command: same_cmd.clone(),
            }),
            command: Some(same_cmd),
            input_patterns: vec!["src/*.txt".to_owned()],
        };
        let static_budget = GateCheckSpec {
            id: CheckId::new("static-budget").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 1400 },
            command: Some(CommandSpec {
                program: PathBuf::from("/bin/sh"),
                args: vec![OsString::from("-c"), OsString::from("wc -l < src/policy.txt")],
                run_timeout: Duration::from_secs(5),
                cleanup_grace: Duration::from_secs(2),
            }),
            input_patterns: vec!["src/*.txt".to_owned()],
        };

        let seed = seed_bytes();
        let vk = ed25519_public_key(&seed);
        let now = UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap();
        let env_bytes = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            &tree_hex,
            &tip_hex,
            &snap.cone,
            &["gate-behavioral", "static-budget"],
            1_764_760_000_000,
        );
        let req = GateRequest {
            expected_repo_id: snap.repo_id,
            expected_base: snap.base,
            expected_tip: snap.tip,
            expected_tree: snap.tree,
            cone: snap.cone,
            checks: vec![behavioral, static_budget],
            receipt: ReceiptEvidence {
                envelope_bytes: env_bytes,
                expected_key_id: GEN3_KEY_ID.to_owned(),
                trusted_verifying_key: vk,
            },
            now,
        };

        // Real positive control + real failing tooth (same command, two isolated trees)
        let GateDecision::Allow(admission) = evaluator.evaluate(&req, &runner) else {
            panic!("real ManagedProcessRunner positive control must admit");
        };
        assert_eq!(admission.checks[0].positive_exit, 0);
        assert_eq!(admission.checks[0].tooth_exit, Some(1));

        // Real failing process returns CheckFailed with real exit code
        let mut fail_req = req.clone();
        let fail_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("exit 7")],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        fail_req.checks[0].command = Some(fail_cmd.clone());
        if let CheckKind::Behavioral(ref mut tooth) = fail_req.checks[0].kind {
            tooth.tooth_command = fail_cmd;
        }
        assert_eq!(
            evaluator.evaluate(&fail_req, &runner),
            GateDecision::Refuse(GateRefusal::CheckFailed {
                check_id: CheckId::new("gate-behavioral").unwrap(),
                exit_code: 7,
            })
        );

        // A timeout must interrupt the command, not just relabel a late exit.
        // Keep the witness outside the disposable snapshot; pass the path as data.
        let completed = repo.join("check-completed");
        let mut timeout_req = req.clone();
        let timeout_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), "sleep 10; : > \"$1\"".into(), "check".into(), completed.clone().into_os_string()],
            run_timeout: Duration::from_millis(120),
            cleanup_grace: Duration::from_secs(3),
        };
        timeout_req.checks[0].command = Some(timeout_cmd.clone());
        if let CheckKind::Behavioral(ref mut tooth) = timeout_req.checks[0].kind {
            tooth.tooth_command = timeout_cmd;
        }
        assert_eq!(
            evaluator.evaluate(&timeout_req, &runner),
            GateDecision::Refuse(GateRefusal::CheckTimedOut {
                check_id: CheckId::new("gate-behavioral").unwrap(),
            })
        );
        assert!(!completed.try_exists().unwrap(), "the timed-out check ran to completion");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn tooth2_evaluate_snapshot_derives_bindings_from_real_git_repo_and_catalog() {
        let repo = make_temp_git_repo("snapshot");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), b"pub fn a() {}\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "base"]);
        let base_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);

        std::fs::write(repo.join("src/gate.rs"), b"pub fn gate() -> bool { true }\n").unwrap();
        std::fs::write(repo.join("scripts/check.py"), b"print('ok')\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "tip"]);
        let tip_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let tree_hex = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);

        let source = GitRepoSnapshotSource::new(
            RepoId::new("akapug/fleet-gen5").unwrap(),
            repo.clone(),
        );
        let snap = source
            .resolve_snapshot(&base_hex, &tip_hex)
            .expect("snapshot must resolve from real git repo");
        assert_eq!(snap.base, GitOid::from_hex(&base_hex).unwrap());
        assert_eq!(snap.tip, GitOid::from_hex(&tip_hex).unwrap());
        assert_eq!(snap.tree, ArtifactTree(GitOid::from_hex(&tree_hex).unwrap()));
        assert!(snap.base_is_ancestor_of_tip);
        assert_eq!(
            snap.cone.blobs.get(&ConePath::new("src/gate.rs").unwrap()),
            Some(&sha256(&[b"pub fn gate() -> bool { true }\n"]))
        );
        assert_eq!(
            snap.cone.blobs.get(&ConePath::new("scripts/check.py").unwrap()),
            Some(&sha256(&[b"print('ok')\n"]))
        );

        let pass_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("echo 1")],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        let rust_check = GateCheckSpec {
            id: CheckId::new("rust-check").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 1400 },
            command: Some(pass_cmd.clone()),
            input_patterns: vec!["src/*.rs".to_owned()],
        };
        let py_check = GateCheckSpec {
            id: CheckId::new("py-check").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 500 },
            command: Some(pass_cmd.clone()),
            input_patterns: vec!["**/*.py".to_owned()],
        };
        let docs_check = GateCheckSpec {
            id: CheckId::new("docs-check").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 500 },
            command: Some(pass_cmd),
            input_patterns: vec!["docs/**/*.md".to_owned()],
        };
        let catalog = CheckCatalog::new(vec![rust_check, py_check, docs_check]);

        let seed = seed_bytes();
        let vk = ed25519_public_key(&seed);
        let ts_ms = 1_764_760_000_000;
        let now = UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap();
        let env_bytes = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            &tree_hex,
            &tip_hex,
            &snap.cone,
            &["rust-check", "py-check"],
            ts_ms,
        );
        let receipt = ReceiptEvidence {
            envelope_bytes: env_bytes,
            expected_key_id: GEN3_KEY_ID.to_owned(),
            trusted_verifying_key: vk,
        };

        let evaluator = GateEvaluator::new(GateConfig::default());
        let decision = evaluator.evaluate_snapshot(
            &source,
            &base_hex,
            &tip_hex,
            &catalog,
            receipt,
            now,
            &ManagedProcessRunner::new(repo.clone()),
        );
        let GateDecision::Allow(admission) = decision else {
            panic!("evaluate_snapshot must admit valid git snapshot, got: {decision:?}");
        };
        let check_ids: Vec<&str> = admission.checks.iter().map(|c| c.check_id.as_str()).collect();
        assert_eq!(check_ids, vec!["rust-check", "py-check"]);

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn tooth3_real_ancestry_changed_paths_set_and_glob_coverage_verification() {
        // 3a: Real glob matching
        assert!(glob_match("foo/*.rs", "foo/bar.rs"));
        assert!(!glob_match("foo/*.rs", "foo/sub/bar.rs"));
        assert!(glob_match("**/*.py", "check.py"));
        assert!(glob_match("**/*.py", "a/b/check.py"));
        assert!(glob_match("a/**/b.rs", "a/b.rs"));
        assert!(glob_match("a/**/b.rs", "a/x/y/b.rs"));
        assert!(glob_match("exact/path.txt", "exact/path.txt"));
        assert!(!glob_match("exact/path.txt", "exact/other.txt"));

        // 3b: Non-ancestor base commit (diverged branch, base != tip!) must be refused
        let repo = make_temp_git_repo("ancestry");
        std::fs::write(repo.join("root.txt"), b"root\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "root"]);
        git_cmd(&repo, &["checkout", "-b", "side"]);
        std::fs::write(repo.join("side.txt"), b"side\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "side"]);
        let side_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);

        git_cmd(&repo, &["checkout", "main"]);
        std::fs::write(repo.join("main.txt"), b"main\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "main"]);
        let main_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let main_tree = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);
        let root_hex = git_cmd(&repo, &["rev-parse", "HEAD~1"]);

        let source = GitRepoSnapshotSource::new(
            RepoId::new("akapug/fleet-gen5").unwrap(),
            repo.clone(),
        );
        assert_eq!(
            source.resolve_snapshot(&side_hex, &main_hex),
            Err(GateRefusal::BaseNotAncestorOfTip)
        );
        assert_eq!(
            source.resolve_snapshot("000000000000000000000000000000000000dead", &main_hex),
            Err(GateRefusal::InvalidBaseCommit)
        );

        // 3c: Same-length changed_paths set mismatch must be refused
        let snap = source.resolve_snapshot(&root_hex, &main_hex).unwrap();
        let pass_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("echo 12")],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        let txt_check = GateCheckSpec {
            id: CheckId::new("txt-check").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 100 },
            command: Some(pass_cmd),
            input_patterns: vec!["*.txt".to_owned()],
        };
        let catalog = CheckCatalog::new(vec![txt_check.clone()]);
        let seed = seed_bytes();
        let vk = ed25519_public_key(&seed);
        let now = UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap();
        let env_bytes = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            &main_tree,
            &main_hex,
            &snap.cone,
            &["txt-check"],
            1_764_760_000_000,
        );
        let mut wrong_paths_req = GateRequest {
            expected_repo_id: snap.repo_id.clone(),
            expected_base: snap.base,
            expected_tip: snap.tip,
            expected_tree: snap.tree,
            cone: InputConeSpec {
                blobs: snap.cone.blobs.clone(),
                changed_paths: vec![ConePath::new("fake.txt").unwrap()], // same len=1, wrong path!
            },
            checks: vec![txt_check.clone()],
            receipt: ReceiptEvidence {
                envelope_bytes: env_bytes.clone(),
                expected_key_id: GEN3_KEY_ID.to_owned(),
                trusted_verifying_key: vk,
            },
            now,
        };
        let evaluator = GateEvaluator::new(GateConfig::default());
        assert_eq!(
            evaluator.evaluate_request_with_snapshot(
                &wrong_paths_req,
                &source,
                &root_hex,
                &main_hex,
                &catalog,
                &StubRunner::green_with_failing_tooth(),
            ),
            GateDecision::Refuse(GateRefusal::ChangedPathsMismatch)
        );

        // 3d: Omitted required catalog check matching input_patterns must be refused
        wrong_paths_req.cone.changed_paths = snap.cone.changed_paths.clone();
        let mut omitted_req = wrong_paths_req.clone();
        omitted_req.checks.clear();
        assert_eq!(
            evaluator.evaluate_request_with_snapshot(
                &omitted_req,
                &source,
                &root_hex,
                &main_hex,
                &catalog,
                &StubRunner::green_with_failing_tooth(),
            ),
            GateDecision::Refuse(GateRefusal::MissingRequiredCheck(
                CheckId::new("txt-check").unwrap()
            ))
        );

        // 3e: Matched changed_path missing from cone.blobs must be refused
        let mut missing_blob_req = valid_request();
        missing_blob_req
            .cone
            .changed_paths
            .push(ConePath::new("rust/crates/fleetd-gates/src/missing.rs").unwrap());
        assert_eq!(
            evaluator.evaluate(&missing_blob_req, &StubRunner::green_with_failing_tooth()),
            GateDecision::Refuse(GateRefusal::ConeMissingMatchedPath {
                check_id: CheckId::new("gate-behavioral").unwrap(),
                path: ConePath::new("rust/crates/fleetd-gates/src/missing.rs").unwrap(),
            })
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn tooth4_isolated_snapshot_trees_apply_tooth_and_require_exact_refusal_marker() {
        let repo = make_temp_git_repo("isolated-tooth");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/guard.txt"), b"guard=init\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "base"]);
        let base_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);

        std::fs::write(repo.join("src/guard.txt"), b"guard=enforced\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "tip"]);
        let tip_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let tree_hex = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);

        let source = GitRepoSnapshotSource::new(
            RepoId::new("akapug/fleet-gen5").unwrap(),
            repo.clone(),
        );
        let snap = source.resolve_snapshot(&base_hex, &tip_hex).unwrap();
        let seed = seed_bytes();
        let vk = ed25519_public_key(&seed);
        let now = UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap();
        let env_bytes = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            &tree_hex,
            &tip_hex,
            &snap.cone,
            &["guard-check"],
            1_764_760_000_000,
        );
        let receipt = ReceiptEvidence {
            envelope_bytes: env_bytes,
            expected_key_id: GEN3_KEY_ID.to_owned(),
            trusted_verifying_key: vk,
        };
        let evaluator = GateEvaluator::new(GateConfig::default());
        let runner = ManagedProcessRunner::new(repo.clone());

        // 4a: Positive runs in isolated tree #1, negative applies tooth to isolated tree #2;
        // check reads relative to cwd, verifies cwd != source repo, writes a sentinel that must
        // NOT leak across trees, and source repo remains completely untouched.
        let repo_canon = std::fs::canonicalize(&repo).unwrap();
        let isolation_script = format!(
            "test \"$(pwd -P)\" != '{}' || {{ echo 'SAME_AS_SOURCE_REPO' >&2; exit 2; }}; \
             test ! -e .positive_sentinel || {{ echo 'TREE_LEAKED_STATE' >&2; exit 3; }}; \
             touch .positive_sentinel; \
             grep -qx 'guard=enforced' src/guard.txt || {{ echo 'GUARD_REFUSED: missing enforcement' >&2; exit 1; }}",
            repo_canon.display()
        );
        let isolated_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(isolation_script)],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        let make_catalog = |cmd: CommandSpec, tooth_bytes: Vec<u8>, marker: &str| {
            let check = GateCheckSpec {
                id: CheckId::new("guard-check").unwrap(),
                kind: CheckKind::Behavioral(ToothSpec {
                    tooth_path: ConePath::new("teeth/guard-bypass.patch").unwrap(),
                    tooth_sha256: sha256(&[&tooth_bytes]),
                    tooth_bytes,
                    expected_exit_code: 1,
                    expected_failure_marker: marker.to_owned(),
                    forbidden_markers: vec![],
                    tooth_command: cmd.clone(),
                }),
                command: Some(cmd),
                input_patterns: vec!["src/*.txt".to_owned()],
            };
            CheckCatalog::new(vec![check])
        };

        let valid_tooth =
            b"--- a/src/guard.txt\n+++ b/src/guard.txt\n@@ -1 +1 @@\n-guard=enforced\n+guard=bypassed\n"
                .to_vec();
        let decision = evaluator.evaluate_snapshot(
            &source,
            &base_hex,
            &tip_hex,
            &make_catalog(isolated_cmd.clone(), valid_tooth.clone(), "GUARD_REFUSED: missing enforcement"),
            receipt.clone(),
            now,
            &runner,
        );
        let GateDecision::Allow(admission) = decision else {
            panic!("isolated snapshot positive+tooth must admit, got: {decision:?}");
        };
        assert_eq!(admission.checks[0].positive_exit, 0);
        assert_eq!(admission.checks[0].tooth_exit, Some(1));
        assert_eq!(
            std::fs::read_to_string(repo.join("src/guard.txt")).unwrap(),
            "guard=enforced\n",
            "source repo must remain untouched"
        );
        assert!(
            !repo.join(".positive_sentinel").exists(),
            "source repo must not receive side effects from isolated runs"
        );
        assert!(
            git_cmd(&repo, &["status", "--porcelain"]).is_empty(),
            "source repo git status must remain clean"
        );

        // 4b: Refuses when tooth_patch fails to apply cleanly
        let bad_tooth =
            b"--- a/src/guard.txt\n+++ b/src/guard.txt\n@@ -1 +1 @@\n-nonexistent-context\n+guard=bypassed\n"
                .to_vec();
        let bad_apply = evaluator.evaluate_snapshot(
            &source,
            &base_hex,
            &tip_hex,
            &make_catalog(isolated_cmd.clone(), bad_tooth, "GUARD_REFUSED: missing enforcement"),
            receipt.clone(),
            now,
            &runner,
        );
        match bad_apply {
            GateDecision::Refuse(GateRefusal::ToothApplyFailed { check_id, reason }) => {
                assert_eq!(check_id, CheckId::new("guard-check").unwrap());
                assert!(!reason.is_empty());
            }
            other => panic!("expected ToothApplyFailed refusal, got: {other:?}"),
        }

        // 4c: Refuses when negative run passes despite tooth applying cleanly (vacuous tooth)
        let vacuous_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("test -f src/guard.txt")],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        assert_eq!(
            evaluator.evaluate_snapshot(
                &source,
                &base_hex,
                &tip_hex,
                &make_catalog(vacuous_cmd, valid_tooth.clone(), "GUARD_REFUSED: missing enforcement"),
                receipt.clone(),
                now,
                &runner,
            ),
            GateDecision::Refuse(GateRefusal::VacuousBehavioralCheck {
                check_id: CheckId::new("guard-check").unwrap(),
            })
        );

        // 4d: Refuses when negative run fails with expected exit code WITHOUT exact refusal marker
        assert_eq!(
            evaluator.evaluate_snapshot(
                &source,
                &base_hex,
                &tip_hex,
                &make_catalog(isolated_cmd.clone(), valid_tooth.clone(), "DIFFERENT_EXACT_MARKER"),
                receipt.clone(),
                now,
                &runner,
            ),
            GateDecision::Refuse(GateRefusal::ToothMissingFailureMarker {
                check_id: CheckId::new("guard-check").unwrap(),
            })
        );

        // 4e: Refuses when tooth_command differs from check.command
        let mismatched_check = GateCheckSpec {
            id: CheckId::new("guard-check").unwrap(),
            kind: CheckKind::Behavioral(ToothSpec {
                tooth_path: ConePath::new("teeth/guard-bypass.patch").unwrap(),
                tooth_sha256: sha256(&[&valid_tooth]),
                tooth_bytes: valid_tooth,
                expected_exit_code: 1,
                expected_failure_marker: "GUARD_REFUSED: missing enforcement".to_owned(),
                forbidden_markers: vec![],
                tooth_command: CommandSpec {
                    program: PathBuf::from("/bin/sh"),
                    args: vec![
                        OsString::from("-c"),
                        OsString::from("echo GUARD_REFUSED: missing enforcement; exit 1"),
                    ],
                    run_timeout: Duration::from_secs(5),
                    cleanup_grace: Duration::from_secs(2),
                },
            }),
            command: Some(isolated_cmd),
            input_patterns: vec!["src/*.txt".to_owned()],
        };
        assert_eq!(
            evaluator.evaluate_snapshot(
                &source,
                &base_hex,
                &tip_hex,
                &CheckCatalog::new(vec![mismatched_check]),
                receipt,
                now,
                &runner,
            ),
            GateDecision::Refuse(GateRefusal::InvalidToothSpec {
                check_id: CheckId::new("guard-check").unwrap(),
                reason: "tooth_command must match check command",
            })
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    // ---- contract.static: the filesystem static contract (gen3 judge.json:10-18, scripts/run_judge.py:189-193) ----
    //
    // A static contract check runs NO command; it reads the bound tree. Each tooth builds a tiny git repo whose
    // `AGENTS.md`/`CLAUDE.md` are exactly the shape under test, resolves it as a real snapshot, and drives the real
    // `ManagedProcessRunner` so the symlink is laid down by git and read off disk — never a stub.

    const CONTRACT_MAX_LINES: u64 = 55;

    fn contract_check(id: &str) -> GateCheckSpec {
        GateCheckSpec {
            id: CheckId::new(id).unwrap(),
            kind: CheckKind::StaticContract(StaticContractSpec {
                max_lines: CONTRACT_MAX_LINES,
                agents_path: ConePath::new("AGENTS.md").unwrap(),
                claude_path: ConePath::new("CLAUDE.md").unwrap(),
                claude_target: "AGENTS.md".to_owned(),
            }),
            command: None,
            input_patterns: vec!["AGENTS.md".to_owned(), "CLAUDE.md".to_owned()],
        }
    }

    /// Build a real git repo whose tip tree holds `agents_bytes` at `AGENTS.md` and, when `claude` is given, an
    /// entry at `CLAUDE.md` made by `make_claude`. Returns `(repo, base_hex, tip_hex, tree_hex)`.
    fn contract_repo(
        tag: &str,
        agents_bytes: &[u8],
        make_claude: impl FnOnce(&Path),
    ) -> (PathBuf, String, String, String) {
        let repo = make_temp_git_repo(tag);
        std::fs::write(repo.join("README"), b"seed\n").unwrap();
        git_cmd(&repo, &["add", "README"]);
        git_cmd(&repo, &["commit", "-m", "base"]);
        let base_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("AGENTS.md"), agents_bytes).unwrap();
        make_claude(&repo);
        git_cmd(&repo, &["add", "-A"]);
        git_cmd(&repo, &["commit", "-m", "tip"]);
        let tip_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let tree_hex = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);
        (repo, base_hex, tip_hex, tree_hex)
    }

    fn claude_symlink(repo: &Path) {
        std::os::unix::fs::symlink("AGENTS.md", repo.join("CLAUDE.md")).unwrap();
    }

    /// Evaluate one contract check over a repo built by `build`, returning the decision.
    fn run_contract(
        tag: &str,
        agents_bytes: &[u8],
        make_claude: impl FnOnce(&Path),
    ) -> (GateDecision, PathBuf) {
        let (repo, base_hex, tip_hex, tree_hex) = contract_repo(tag, agents_bytes, make_claude);
        let req = review_request(
            &repo,
            &base_hex,
            &tip_hex,
            &tree_hex,
            vec![contract_check("contract.static")],
        );
        let decision = GateEvaluator::new(GateConfig::default())
            .evaluate(&req, &ManagedProcessRunner::new(repo.clone()));
        (decision, repo)
    }

    /// TOOTH 1 — EMPTY CONTRACT: a zero-line `AGENTS.md` is refused; a ONE-LINE file is the control that admits,
    /// proving the rule is "not empty", not "at least N". gen3 `scripts/run_judge.py:190`: `0 < len(splitlines())`.
    #[test]
    fn contract_tooth_empty_is_refused_and_one_line_admits() {
        let (empty, empty_repo) = run_contract("contract-empty", b"", claude_symlink);
        assert!(
            format!("{empty:?}").contains("StaticBudgetEmpty"),
            "an empty AGENTS.md fails gen3's `0 <` bound and must refuse, got {empty:?}"
        );
        let (one, one_repo) = run_contract("contract-one", b"only line\n", claude_symlink);
        assert!(
            matches!(one, GateDecision::Allow(_)),
            "a one-line AGENTS.md with the canonical symlink must admit, got {one:?}"
        );
        let _ = std::fs::remove_dir_all(empty_repo);
        let _ = std::fs::remove_dir_all(one_repo);
    }

    /// TOOTH 2 — SYMLINK: gen3 `scripts/run_judge.py:191-192` requires `CLAUDE.md` be a symlink whose stored target is
    /// exactly `AGENTS.md`. A correct port admits the canonical tree and refuses a tree where `CLAUDE.md` is a regular
    /// file. This is the tooth the earlier permissive port could not fail. It is NOT the snapshot symlink-leak test at
    /// the crate's tail (that one proves a tooth patch cannot write through a symlink); this is a different invariant.
    #[test]
    fn contract_tooth_symlink_is_required() {
        // Canonical: CLAUDE.md is a symlink to AGENTS.md -> admits.
        let (ok, ok_repo) = run_contract("contract-symlink-ok", b"line\n", claude_symlink);
        assert!(
            matches!(ok, GateDecision::Allow(_)),
            "canonical CLAUDE.md -> AGENTS.md must admit, got {ok:?}"
        );
        // CLAUDE.md is a regular FILE whose content is the same text -> gen3's `is_symlink()` is false -> refuse.
        let (regular, regular_repo) = run_contract("contract-symlink-file", b"line\n", |repo| {
            std::fs::write(repo.join("CLAUDE.md"), b"AGENTS.md\n").unwrap();
        });
        assert!(
            format!("{regular:?}").contains("StaticContractNotSymlink"),
            "a regular CLAUDE.md is not a symlink and must refuse, got {regular:?}"
        );
        // A symlink to './AGENTS.md' is a DIFFERENT stored target than 'AGENTS.md' -> gen3's readlink compare fails.
        let (wrong, wrong_repo) = run_contract("contract-symlink-wrong", b"line\n", |repo| {
            std::os::unix::fs::symlink("./AGENTS.md", repo.join("CLAUDE.md")).unwrap();
        });
        assert!(
            format!("{wrong:?}").contains("StaticContractWrongSymlinkTarget"),
            "a link to ./AGENTS.md is not the stored target AGENTS.md and must refuse, got {wrong:?}"
        );
        let _ = std::fs::remove_dir_all(ok_repo);
        let _ = std::fs::remove_dir_all(regular_repo);
        let _ = std::fs::remove_dir_all(wrong_repo);
    }

    /// TOOTH 3 — OVER BUDGET: `max_lines + 1` lines refused, `max_lines` lines admitted. gen3
    /// `scripts/run_judge.py:190`: `n <= max_lines`. A `<` that should be `<=` (or the reverse) shows up here.
    #[test]
    fn contract_tooth_over_budget_is_refused() {
        let over = "x\n".repeat(CONTRACT_MAX_LINES as usize + 1).into_bytes();
        let (refused, refused_repo) = run_contract("contract-over", &over, claude_symlink);
        assert!(
            format!("{refused:?}").contains("StaticBudgetExceeded"),
            "max_lines+1 lines must refuse, got {refused:?}"
        );
        // "x\n" repeated n times is exactly n lines in Python splitlines(); no extra trailing newline.
        let at = "x\n".repeat(CONTRACT_MAX_LINES as usize).into_bytes();
        assert_eq!(
            python_splitlines_len(std::str::from_utf8(&at).unwrap()),
            CONTRACT_MAX_LINES as usize
        );
        let (admitted, admitted_repo) = run_contract("contract-at", &at, claude_symlink);
        assert!(
            matches!(admitted, GateDecision::Allow(_)),
            "exactly max_lines lines must admit, got {admitted:?}"
        );
        let _ = std::fs::remove_dir_all(refused_repo);
        let _ = std::fs::remove_dir_all(admitted_repo);
    }

    /// TOOTH 4 — EXACTLY AT BUDGET boundary is one past the boundary, not the over-budget tooth: this pins
    /// `max_lines` admits and `max_lines + 1` refuses in ONE assertion pair, the boundary the original bug sat on.
    /// gen3 `scripts/run_judge.py:190` line is `0 < n <= max_lines` — inclusive at the top. A trailing newline is one
    /// line in Python `splitlines()`; the count below is `CONTRACT_MAX_LINES`, not `+1`.
    #[test]
    fn contract_tooth_boundary_is_inclusive_at_max_lines() {
        // File ends WITHOUT a trailing newline: `x\n` repeated (n-1) times then `x` = exactly n lines.
        let n = CONTRACT_MAX_LINES as usize;
        let mut exact = "x\n".repeat(n - 1);
        exact.push('x');
        assert_eq!(
            python_splitlines_len(&exact),
            n,
            "fixture must be exactly n lines"
        );
        let (admitted, admitted_repo) =
            run_contract("contract-exact", exact.as_bytes(), claude_symlink);
        assert!(
            matches!(admitted, GateDecision::Allow(_)),
            "exactly max_lines lines (no trailing newline) must admit, got {admitted:?}"
        );

        let mut one_over = "x\n".repeat(n);
        one_over.push('x');
        assert_eq!(
            python_splitlines_len(&one_over),
            n + 1,
            "fixture must be n+1 lines"
        );
        let (refused, refused_repo) =
            run_contract("contract-exact-over", one_over.as_bytes(), claude_symlink);
        assert!(
            format!("{refused:?}").contains("StaticBudgetExceeded"),
            "one line over the budget must refuse, got {refused:?}"
        );
        let _ = std::fs::remove_dir_all(admitted_repo);
        let _ = std::fs::remove_dir_all(refused_repo);
    }

    /// The port counts lines exactly as CPython `str.splitlines()`: every expected count here was read from CPython
    /// (`'' -> 0`, `'\n' -> 1`, `'a\r\nb' -> 2`, `'a\n\n' -> 2`), because a stray boundary char would move the budget.
    #[test]
    fn python_splitlines_len_matches_cpython() {
        for (text, want) in [
            ("", 0usize),
            ("\n", 1),
            ("a", 1),
            ("a\n", 1),
            ("a\r\nb", 2),
            ("a\rb", 2),
            ("a\x0bb", 2),
            ("a\x0cb", 2),
            ("a\x1cb", 2),
            ("a\u{85}b", 2),
            ("a\u{2028}b", 2),
            ("a\u{2029}b", 2),
            ("a\n\n", 2),
            ("a\nb\n", 2),
            ("a\r\n", 1),
        ] {
            assert_eq!(
                python_splitlines_len(text),
                want,
                "splitlines_len({text:?})"
            );
        }
    }

    /// A command on a contract check is refused (gen3's `contract.static` carries none), and a contract on a bound tree
    /// whose `AGENTS.md` is a directory is refused — `contract.is_file()` is false. Both are refusals, never passes.
    #[test]
    fn contract_refuses_a_command_and_a_non_file() {
        let mut with_command = valid_request();
        with_command.checks = vec![contract_check("contract.static")];
        with_command.checks[0].command = Some(CommandSpec {
            program: PathBuf::from("/bin/true"),
            args: vec![],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(1),
        });
        let evaluator = GateEvaluator::new(GateConfig::default());
        let decision = evaluator.validate_request(&with_command, &BTreeSet::new());
        assert!(
            format!("{decision:?}").contains("InvalidContractSpec"),
            "a contract must carry no command, got {decision:?}"
        );

        let (repo, base_hex, tip_hex, tree_hex) =
            contract_repo("contract-isdir", b"placeholder\n", |repo| {
                // Make AGENTS.md a directory whose single child is an EMPTY file: no non-empty line moves the change set
                // past the contract's own input cone, so the refusal reached is the `is_file()` one, not a cone mismatch.
                std::fs::remove_file(repo.join("AGENTS.md")).unwrap();
                std::fs::create_dir(repo.join("AGENTS.md")).unwrap();
                std::fs::write(repo.join("AGENTS.md").join("inner"), b"").unwrap();
                claude_symlink(repo);
            });
        let mut dir_check = contract_check("contract.static");
        // The tip adds AGENTS.md as a directory holding one child; cover that child in the check's cone so the
        // refusal that decides is the `is_file()` one, not a cone mismatch.
        dir_check.input_patterns.push("AGENTS.md/**".to_owned());
        let req = review_request(&repo, &base_hex, &tip_hex, &tree_hex, vec![dir_check]);
        let decision = GateEvaluator::new(GateConfig::default())
            .evaluate(&req, &ManagedProcessRunner::new(repo.clone()));
        assert!(
            format!("{decision:?}").contains("StaticContractNotAFile"),
            "AGENTS.md a directory is not a file and must refuse, got {decision:?}"
        );
        let _ = std::fs::remove_dir_all(repo);
    }


    /// Parity table (review/duty04-static-fs-b8b6d48): every shape below was run through gen3's own judge on fab
    /// (`scripts/run_judge.py` `worktree()` then `execute()` with `judge.json`'s `contract.static`, job
    /// job_f0c204bd6f2938f4493ba9ce at gen3 7ac4ceb68f). `gen3` is that run's verdict: PASS (exit 0), FAIL (exit 1,
    /// "invalid static contract", gen3 names no cause), or ERROR (`read_text` raised). The port must refuse every
    /// FAIL/ERROR shape, naming the cause, and admit every PASS shape, except the two links that leave the bound tree
    /// (see `contract_reads_only_the_bound_tree`).
    #[test]
    fn contract_matches_gen3_on_every_tree_shape() {
        type Build = fn(&Path);
        fn link(target: &str, at: &Path) {
            let _ = std::fs::remove_file(at);
            std::os::unix::fs::symlink(target, at).unwrap();
        }
        let cases: [(&str, &[u8], Build, &str, &str); 13] = [
            ("canonical", b"line\n", |r| claude_symlink(r), "PASS", "Allow"),
            ("claude-missing", b"line\n", |_| {}, "FAIL", "StaticContractMissingSymlink"),
            ("claude-regular", b"line\n", |r| std::fs::write(r.join("CLAUDE.md"), b"AGENTS.md\n").unwrap(), "FAIL", "StaticContractNotSymlink"),
            ("claude-wrong", b"line\n", |r| link("README", &r.join("CLAUDE.md")), "FAIL", "StaticContractWrongSymlinkTarget"),
            ("claude-dotslash", b"line\n", |r| link("./AGENTS.md", &r.join("CLAUDE.md")), "FAIL", "StaticContractWrongSymlinkTarget"),
            ("claude-dangling", b"line\n", |r| link("NOPE.md", &r.join("CLAUDE.md")), "FAIL", "StaticContractWrongSymlinkTarget"),
            ("agents-missing", b"line\n", |r| { std::fs::remove_file(r.join("AGENTS.md")).unwrap(); claude_symlink(r) }, "FAIL", "StaticContractMissing"),
            ("agents-empty", b"", |r| claude_symlink(r), "FAIL", "StaticBudgetEmpty"),
            ("agents-crlf-at-max", b"", |r| { std::fs::write(r.join("AGENTS.md"), "x\r\n".repeat(CONTRACT_MAX_LINES as usize)).unwrap(); claude_symlink(r) }, "PASS", "Allow"),
            ("agents-u2028", "a\u{2028}b\n".as_bytes(), |r| claude_symlink(r), "PASS", "Allow"),
            ("agents-link-in-tree", b"", |r| {
                std::fs::create_dir(r.join("docs")).unwrap();
                std::fs::write(r.join("docs/real.md"), b"one\n").unwrap();
                link("docs/real.md", &r.join("AGENTS.md"));
                claude_symlink(r)
            }, "PASS", "Allow"),
            ("agents-dir", b"", |r| {
                std::fs::remove_file(r.join("AGENTS.md")).unwrap();
                std::fs::create_dir(r.join("AGENTS.md")).unwrap();
                std::fs::write(r.join("AGENTS.md/inner"), b"").unwrap();
                claude_symlink(r)
            }, "FAIL", "StaticContractNotAFile"),
            ("agents-invalid-utf8", b"\xff\xfe\n", |r| claude_symlink(r), "ERROR", "StaticContractUnreadable"),
        ];
        let mut wrong = Vec::new();
        for (tag, agents, build, gen3, want) in cases {
            let (repo, base_hex, tip_hex, tree_hex) = contract_repo(&format!("contract-parity-{tag}"), agents, build);
            let mut check = contract_check("contract.static");
            check.input_patterns.extend(["AGENTS.md/**".to_owned(), "docs/**".to_owned()]);
            let req = review_request(&repo, &base_hex, &tip_hex, &tree_hex, vec![check]);
            let got = GateEvaluator::new(GateConfig::default()).evaluate(&req, &ManagedProcessRunner::new(repo.clone()));
            let ok = match want {
                "Allow" => matches!(got, GateDecision::Allow(_)),
                name => format!("{got:?}").contains(&format!("{name} {{")),
            };
            if !ok {
                wrong.push(format!("{tag} (gen3 {gen3}): want {want}, got {got:?}"));
            }
            let _ = std::fs::remove_dir_all(repo);
        }
        assert!(wrong.is_empty(), "port disagrees with gen3:\n{}", wrong.join("\n"));
    }

    /// The contract is a fact about the BOUND TREE. An `AGENTS.md` that is a symlink leaving the tree (an absolute
    /// host path, or a relative path climbing out) measures a host file the receipt never bound, so the verdict would
    /// follow the host, not the tree. gen3 PASSES both shapes (job_f0c204bd6f2938f4493ba9ce: `agents_symlink_abs_host`
    /// and `agents_symlink_escape_rel` exit 0 on /etc/hostname, since `Path.is_file()` and `read_text()` follow
    /// links); the port refuses them by name, a deliberate departure from gen3 (a gen3 hole, not a behaviour to keep).
    /// An in-tree link still admits (the parity table above).
    #[test]
    fn contract_reads_only_the_bound_tree() {
        let outside = make_temp_git_repo("contract-outside-host");
        let host_file = outside.join("HOST-AGENTS.md");
        std::fs::write(&host_file, b"one host line\n").unwrap();
        let abs = host_file.to_str().unwrap().to_owned();
        let climb = format!("{}{}", "../".repeat(32), abs.trim_start_matches('/'));
        for (tag, target) in [("abs", abs.clone()), ("climb", climb)] {
            let (repo, base_hex, tip_hex, tree_hex) = contract_repo(&format!("contract-escape-{tag}"), b"", |r| {
                claude_symlink(r);
            });
            // Replace AGENTS.md with the escaping link in a second commit, so the tip tree holds a 120000 entry.
            std::fs::remove_file(repo.join("AGENTS.md")).unwrap();
            std::os::unix::fs::symlink(&target, repo.join("AGENTS.md")).unwrap();
            git_cmd(&repo, &["add", "-A"]);
            git_cmd(&repo, &["commit", "-m", "escape"]);
            let tip_hex2 = git_cmd(&repo, &["rev-parse", "HEAD"]);
            let tree_hex2 = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);
            let _ = (tip_hex, tree_hex);
            let req = review_request(&repo, &base_hex, &tip_hex2, &tree_hex2, vec![contract_check("contract.static")]);
            let got = GateEvaluator::new(GateConfig::default()).evaluate(&req, &ManagedProcessRunner::new(repo.clone()));
            assert!(
                format!("{got:?}").contains("StaticContractOutsideTree {"),
                "{tag}: AGENTS.md -> {target} reads a host file outside the bound tree and must refuse, got {got:?}"
            );
            let _ = std::fs::remove_dir_all(repo);
        }
        let _ = std::fs::remove_dir_all(outside);
    }

    // ---- cross-family review teeth (review/duty04-gate-union-522e1337) ----

    fn review_repo(tag: &str) -> (PathBuf, String, String, String) {
        let repo = make_temp_git_repo(tag);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/policy.txt"), b"mode=init\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "base"]);
        let base_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("src/policy.txt"), b"mode=strict\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-m", "tip"]);
        let tip_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let tree_hex = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);
        (repo, base_hex, tip_hex, tree_hex)
    }

    fn review_sh(script: &str) -> CommandSpec {
        CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            run_timeout: Duration::from_secs(20),
            cleanup_grace: Duration::from_secs(3),
        }
    }

    fn review_behavioral(cmd: CommandSpec, forbidden: &[&str]) -> GateCheckSpec {
        let tooth_bytes =
            b"--- a/src/policy.txt\n+++ b/src/policy.txt\n@@ -1 +1 @@\n-mode=strict\n+mode=relaxed\n"
                .to_vec();
        GateCheckSpec {
            id: CheckId::new("policy-check").unwrap(),
            kind: CheckKind::Behavioral(ToothSpec {
                tooth_path: ConePath::new("teeth/policy-bypass.patch").unwrap(),
                tooth_sha256: sha256(&[&tooth_bytes]),
                tooth_bytes,
                expected_exit_code: 1,
                expected_failure_marker: "ASSERTION_FAILED".to_owned(),
                forbidden_markers: forbidden.iter().map(|m| (*m).to_owned()).collect(),
                tooth_command: cmd.clone(),
            }),
            command: Some(cmd),
            input_patterns: vec!["src/*.txt".to_owned()],
        }
    }

    fn review_request(
        repo: &Path,
        base_hex: &str,
        tip_hex: &str,
        tree_hex: &str,
        checks: Vec<GateCheckSpec>,
    ) -> GateRequest {
        let source = GitRepoSnapshotSource::new(RepoId::new("akapug/fleet-gen5").unwrap(), repo.to_path_buf());
        let snap = source.resolve_snapshot(base_hex, tip_hex).unwrap();
        let seed = seed_bytes();
        let ids: Vec<String> = checks.iter().map(|c| c.id.as_str().to_owned()).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let env_bytes = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            tree_hex,
            tip_hex,
            &snap.cone,
            &id_refs,
            1_764_760_000_000,
        );
        GateRequest {
            expected_repo_id: snap.repo_id,
            expected_base: snap.base,
            expected_tip: snap.tip,
            expected_tree: ArtifactTree(GitOid::from_hex(tree_hex).unwrap()),
            cone: snap.cone,
            checks,
            receipt: ReceiptEvidence {
                envelope_bytes: env_bytes,
                expected_key_id: GEN3_KEY_ID.to_owned(),
                trusted_verifying_key: ed25519_public_key(&seed),
            },
            now: UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap(),
        }
    }

    /// F1b (review cure): gen3 `scripts/run_judge.py:190` bounds the static contract on BOTH sides,
    /// `0 < len(contract.splitlines()) <= max_lines`. The branch enforced only the upper side, so a measured
    /// 0 (an empty contract) admitted. Red before the cure (returned `Ok([... positive_exit: 0 ...])`);
    /// green after. A `measured: 1` control proves the cure refuses empty, not every small count.
    #[test]
    fn review_f1b_zero_line_contract_is_refused_and_a_positive_count_still_admits() {
        let mut req = valid_request();
        req.checks.retain(|c| matches!(c.kind, CheckKind::StaticBudget { .. }));
        req.receipt.envelope_bytes = Vec::new();
        let evaluator = GateEvaluator::new(GateConfig::default());
        let mut zero = StubRunner::green_with_failing_tooth();
        zero.positive.combined_output = "0\n".to_owned();
        let decision = evaluator.execute_checks(&req, &zero);
        assert!(
            format!("{decision:?}").contains("StaticBudgetEmpty"),
            "a zero-line contract is invalid in gen3 (0 < lines); must refuse, got {decision:?}"
        );
        // Control: one line is above the lower bound and below 1400, so it still admits.
        let mut one = StubRunner::green_with_failing_tooth();
        one.positive.combined_output = "1\n".to_owned();
        let decision = evaluator.execute_checks(&req, &one);
        assert!(
            decision.is_ok(),
            "a one-line contract inside the budget must still admit, got {decision:?}"
        );
    }

    /// F1: a static budget's max_budget is the check, not a label. gen3 run_judge.py:189-193 refuses a
    /// static contract over its line budget; a measured value over max_budget must never admit.
    #[test]
    fn review_f1_static_budget_over_its_max_is_refused() {
        let mut req = valid_request();
        req.checks.retain(|c| matches!(c.kind, CheckKind::StaticBudget { .. }));
        req.receipt.envelope_bytes = Vec::new();
        let evaluator = GateEvaluator::new(GateConfig::default());
        let mut over = StubRunner::green_with_failing_tooth();
        over.positive.combined_output = "1500\n".to_owned();
        // The stub request's receipt names both checks; run execute_checks directly so only the budget decides.
        let decision = evaluator.execute_checks(&req, &over);
        assert!(
            format!("{decision:?}").contains("StaticBudgetExceeded"),
            "a measured 1500 against max_budget 1400 must refuse, got {decision:?}"
        );
        let mut unreadable = StubRunner::green_with_failing_tooth();
        unreadable.positive.combined_output = "ok\n".to_owned();
        let decision = evaluator.execute_checks(&req, &unreadable);
        assert!(
            format!("{decision:?}").contains("StaticBudgetUnreadable"),
            "a budget run that prints no measurement is Unknown, never a pass, got {decision:?}"
        );
    }

    /// F2: the admission binds expected_tree (possibly a prospective merge tree), so the checks must run
    /// on that tree. gen3 run_judge.py:296 materializes worktree(root, tree, candidate), never the tip.
    #[test]
    fn review_f2_checks_run_on_the_bound_tree_not_the_tip() {
        let (repo, base_hex, tip_hex, _tip_tree) = review_repo("review-f2");
        git_cmd(&repo, &["checkout", "-q", "-b", "other"]);
        std::fs::write(repo.join("src/policy.txt"), b"mode=relaxed\n").unwrap();
        git_cmd(&repo, &["commit", "-q", "-am", "other tree"]);
        let other_tree = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);
        git_cmd(&repo, &["checkout", "-q", "main"]);
        let cmd = review_sh("grep -qx 'mode=strict' src/policy.txt || { echo ASSERTION_FAILED; exit 1; }");
        let req = review_request(&repo, &base_hex, &tip_hex, &other_tree, vec![review_behavioral(cmd, &[])]);
        let decision = GateEvaluator::new(GateConfig::default())
            .evaluate(&req, &ManagedProcessRunner::new(repo.clone()));
        let _ = std::fs::remove_dir_all(&repo);
        assert_eq!(
            decision,
            GateDecision::Refuse(GateRefusal::CheckFailed {
                check_id: CheckId::new("policy-check").unwrap(),
                exit_code: 1,
            }),
            "the bound tree fails the check; running the tip instead admitted it"
        );
    }

    /// F3: a forbidden marker past the runner's capture cap must not vanish. A truncated read is not the
    /// whole output (readers never collapse), so it refuses instead of matching markers on a prefix.
    #[test]
    fn review_f3_truncated_output_never_hides_a_forbidden_marker() {
        let (repo, base_hex, tip_hex, tree_hex) = review_repo("review-f3");
        let cmd = review_sh(
            "grep -qx 'mode=strict' src/policy.txt || { echo ASSERTION_FAILED; head -c 1200000 /dev/zero | tr '\\0' x; echo; echo PANIC_CRASH; exit 1; }",
        );
        let req = review_request(&repo, &base_hex, &tip_hex, &tree_hex, vec![review_behavioral(cmd, &["PANIC_CRASH"])]);
        let config = GateConfig { max_output_bytes: 8 * 1024 * 1024, ..GateConfig::default() };
        let decision = GateEvaluator::new(config).evaluate(&req, &ManagedProcessRunner::new(repo.clone()));
        let _ = std::fs::remove_dir_all(&repo);
        assert!(
            !matches!(decision, GateDecision::Allow(_)),
            "the tooth crashed (PANIC_CRASH past the capture cap) and was admitted"
        );
    }

    /// F4: every step of a run is inside its deadline. A git that hangs while the snapshot tree is
    /// materialized must end at run_until, not whenever git returns.
    #[test]
    fn review_f4_materializing_git_is_bounded_by_the_run_deadline() {
        let (repo, _base, tip_hex, _tree) = review_repo("review-f4");
        let fake_git = repo.join("slow-git");
        fleetd_infra::fs::replace_unsynced(&fake_git, b"#!/bin/sh\nsleep 20\n: > \"$0.completed\"\n", fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
        let mut runner = ManagedProcessRunner::new(repo.clone());
        runner.git_program = fake_git;
        let start = Instant::now();
        let run_until = Deadline::from_start(start, Duration::from_millis(300)).unwrap();
        let clean_until = Deadline::from_start(run_until.instant(), Duration::from_secs(2)).unwrap();
        let result = runner.run(
            Path::new("/bin/true"),
            &[],
            GitOid::from_hex(&tip_hex).unwrap(),
            run_until,
            clean_until,
            None,
        );
        let completed = repo.join("slow-git.completed").try_exists().unwrap();
        let _ = std::fs::remove_dir_all(&repo);
        assert!(matches!(&result, Err(RunnerError::SnapshotMaterializeFailed(why))
            if why.starts_with("git read-tree: timed out")), "wrong materialization failure: {result:?}");
        assert!(!completed, "git ran to completion instead of stopping at run_until");
    }

    /// F5: changed paths are read NUL-delimited; a quoted non-ASCII name is a real path, not an error.
    #[test]
    fn review_f5_non_ascii_changed_path_resolves() {
        let (repo, _base, tip_hex, _tree) = review_repo("review-f5");
        std::fs::write(repo.join("src/caf\u{e9}.txt"), b"x\n").unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-q", "-m", "accent"]);
        let tip2 = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let source = GitRepoSnapshotSource::new(RepoId::new("akapug/fleet-gen5").unwrap(), repo.clone());
        let snap = source.resolve_snapshot(&tip_hex, &tip2);
        let _ = std::fs::remove_dir_all(&repo);
        let snap = snap.expect("a non-ASCII changed path must resolve");
        assert_eq!(snap.cone.changed_paths, vec![ConePath::new("src/caf\u{e9}.txt").unwrap()]);
    }

    /// Probe (the brief's hunt): an untrusted tooth patch never writes outside its isolated tree, by a
    /// parent path or through a symlink the snapshot carries.
    #[test]
    fn review_probe_tooth_patch_cannot_escape_the_tree() {
        let (repo, _base, _tip, _tree) = review_repo("review-escape");
        let outside = repo.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("src/link")).unwrap();
        git_cmd(&repo, &["add", "src/link"]);
        git_cmd(&repo, &["commit", "-q", "-m", "link"]);
        let tip = GitOid::from_hex(&git_cmd(&repo, &["rev-parse", "HEAD"])).unwrap();
        let runner = ManagedProcessRunner::new(repo.clone());
        let new_link = format!(
            "diff --git a/src/newlink b/src/newlink\nnew file mode 120000\n--- /dev/null\n+++ b/src/newlink\n@@ -0,0 +1 @@\n+{}\n\\ No newline at end of file\ndiff --git a/src/newlink/pwned-new b/src/newlink/pwned-new\nnew file mode 100644\n--- /dev/null\n+++ b/src/newlink/pwned-new\n@@ -0,0 +1 @@\n+pwned\n",
            outside.display()
        );
        let patches: [&[u8]; 3] = [
            b"diff --git a/../../pwned-parent b/../../pwned-parent\nnew file mode 100644\n--- /dev/null\n+++ b/../../pwned-parent\n@@ -0,0 +1 @@\n+pwned\n",
            b"diff --git a/src/link/pwned-link b/src/link/pwned-link\nnew file mode 100644\n--- /dev/null\n+++ b/src/link/pwned-link\n@@ -0,0 +1 @@\n+pwned\n",
            new_link.as_bytes(),
        ];
        for patch in patches {
            let start = Instant::now();
            let run_until = Deadline::from_start(start, Duration::from_secs(10)).unwrap();
            let clean_until = Deadline::from_start(run_until.instant(), Duration::from_secs(2)).unwrap();
            let result = runner.run(Path::new("/bin/true"), &[], tip, run_until, clean_until, Some(patch));
            assert!(
                matches!(result, Err(RunnerError::ToothApplyFailed(_))),
                "an escaping patch must be refused: {result:?}"
            );
        }
        let leaked = std::fs::read_dir(&outside).unwrap().count();
        let parent_leak = std::env::temp_dir().join("pwned-parent").exists();
        let _ = std::fs::remove_dir_all(&repo);
        assert_eq!(leaked, 0, "a tooth patch wrote through the snapshot's symlink");
        assert!(!parent_leak, "a tooth patch wrote above its tree");
    }

    /// Probe: every exit of a run (pass, failed apply, timeout) leaves its scratch root empty.
    #[test]
    fn review_probe_every_run_path_leaves_scratch_empty() {
        let (repo, _base, tip_hex, _tree) = review_repo("review-cleanup");
        let scratch = repo.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let mut runner = ManagedProcessRunner::new(repo.clone());
        runner.scratch_root = scratch.clone();
        let tip = GitOid::from_hex(&tip_hex).unwrap();
        let bad_patch: &[u8] = b"--- a/src/policy.txt\n+++ b/src/policy.txt\n@@ -1 +1 @@\n-no-such-line\n+x\n";
        let cases: [(&str, Option<&[u8]>, Duration); 3] = [
            ("/bin/true", None, Duration::from_secs(10)),
            ("/bin/true", Some(bad_patch), Duration::from_secs(10)),
            ("/bin/sleep", None, Duration::from_millis(300)),
        ];
        for (program, patch, timeout) in cases {
            let start = Instant::now();
            let run_until = Deadline::from_start(start, timeout).unwrap();
            let clean_until = Deadline::from_start(run_until.instant(), Duration::from_secs(3)).unwrap();
            let args = if program == "/bin/sleep" { vec![OsString::from("20")] } else { vec![] };
            let _ = runner.run(Path::new(program), &args, tip, run_until, clean_until, patch);
            let left: Vec<_> = std::fs::read_dir(&scratch).unwrap().map(|e| e.unwrap().path()).collect();
            assert!(left.is_empty(), "{program} {patch:?} left {left:?}");
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// CONE ruling (39d15a9a): hash EVERY tree path matching a passed check's input_patterns
    /// (matching Gen3 run_judge.py:428, 334-336), NOT only changed_paths, and emit NO
    /// FLEET-DELETED-BLOB-V1 sentinel for deleted paths. A Gen3-shaped receipt over the same
    /// artifact must verify under Gen5.
    #[test]
    fn tooth_gen3_cone_hashes_full_matched_tree_and_drops_deleted_sentinel() {
        let repo = make_temp_git_repo("gen3-cone");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        let lib_bytes = b"pub fn helper() -> u32 { 42 }\n";
        let old_bytes = b"pub fn old_removed() {}\n";
        let doc_bytes = b"# unrelated doc\n";
        std::fs::write(repo.join("src/lib.rs"), lib_bytes).unwrap();
        std::fs::write(repo.join("src/old.rs"), old_bytes).unwrap();
        std::fs::write(repo.join("docs/readme.md"), doc_bytes).unwrap();
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-q", "-m", "base"]);
        let base_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);

        let main_bytes = b"pub fn main() -> u32 { crate::helper() }\n";
        std::fs::write(repo.join("src/main.rs"), main_bytes).unwrap();
        std::fs::remove_file(repo.join("src/old.rs")).unwrap();
        git_cmd(&repo, &["add", "-A"]);
        git_cmd(&repo, &["commit", "-q", "-m", "tip"]);
        let tip_hex = git_cmd(&repo, &["rev-parse", "HEAD"]);
        let tree_hex = git_cmd(&repo, &["rev-parse", "HEAD^{tree}"]);

        let source = GitRepoSnapshotSource::new(
            RepoId::new("akapug/fleet-gen5").unwrap(),
            repo.clone(),
        );
        let snap = source.resolve_snapshot(&base_hex, &tip_hex).expect("snapshot must resolve");
        // Deleted path must NOT carry a synthetic FLEET-DELETED-BLOB-V1 entry in cone.blobs.
        assert!(
            !snap.cone.blobs.contains_key(&ConePath::new("src/old.rs").unwrap()),
            "deleted path must not have a synthetic blob hash in snapshot cone"
        );
        // Unchanged tree path must be present in snapshot tree blobs.
        assert_eq!(
            snap.cone.blobs.get(&ConePath::new("src/lib.rs").unwrap()),
            Some(&sha256(&[lib_bytes])),
            "unchanged tree blob src/lib.rs must be hashed"
        );

        // Build a Gen3-shaped receipt (matching run_judge.py:332-358):
        // blobs = ALL tree paths matching rust-check's input_patterns ("src/*.rs"),
        // i.e. BOTH unchanged src/lib.rs AND changed src/main.rs, excluding docs/readme.md
        // and excluding deleted src/old.rs.
        let mut gen3_blobs = BTreeMap::new();
        gen3_blobs.insert(ConePath::new("src/lib.rs").unwrap(), sha256(&[lib_bytes]));
        gen3_blobs.insert(ConePath::new("src/main.rs").unwrap(), sha256(&[main_bytes]));
        let gen3_cone = InputConeSpec {
            blobs: gen3_blobs,
            changed_paths: snap.cone.changed_paths.clone(),
        };

        let pass_cmd = CommandSpec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("echo 12")],
            run_timeout: Duration::from_secs(5),
            cleanup_grace: Duration::from_secs(2),
        };
        let rust_check = GateCheckSpec {
            id: CheckId::new("rust-check").unwrap(),
            kind: CheckKind::StaticBudget { max_budget: 1400 },
            command: Some(pass_cmd),
            input_patterns: vec!["src/*.rs".to_owned()],
        };
        let catalog = CheckCatalog::new(vec![rust_check]);

        let seed = seed_bytes();
        let vk = ed25519_public_key(&seed);
        let ts_ms = 1_764_760_000_000;
        let now = UtcTimestamp::from_unix_parts(1_764_760_010, 0).unwrap();
        let gen3_env = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            &tree_hex,
            &tip_hex,
            &gen3_cone,
            &["rust-check"],
            ts_ms,
        );
        let evaluator = GateEvaluator::new(GateConfig::default());
        let decision = evaluator.evaluate_snapshot(
            &source,
            &base_hex,
            &tip_hex,
            &catalog,
            ReceiptEvidence {
                envelope_bytes: gen3_env,
                expected_key_id: GEN3_KEY_ID.to_owned(),
                trusted_verifying_key: vk,
            },
            now,
            &ManagedProcessRunner::new(repo.clone()),
        );
        assert!(
            matches!(decision, GateDecision::Allow(_)),
            "Gen3-shaped receipt over full matched tree must verify under Gen5, got: {decision:?}"
        );

        // Negative tooth: a receipt hashing ONLY changed_paths (missing unchanged src/lib.rs) must be refused!
        let mut changed_only_blobs = BTreeMap::new();
        changed_only_blobs.insert(ConePath::new("src/main.rs").unwrap(), sha256(&[main_bytes]));
        let changed_only_cone = InputConeSpec {
            blobs: changed_only_blobs,
            changed_paths: snap.cone.changed_paths.clone(),
        };
        let bad_env = sign_test_envelope(
            &seed,
            GEN3_KEY_ID,
            "akapug/fleet-gen5",
            &tree_hex,
            &tip_hex,
            &changed_only_cone,
            &["rust-check"],
            ts_ms,
        );
        let bad_decision = evaluator.evaluate_snapshot(
            &source,
            &base_hex,
            &tip_hex,
            &catalog,
            ReceiptEvidence {
                envelope_bytes: bad_env,
                expected_key_id: GEN3_KEY_ID.to_owned(),
                trusted_verifying_key: vk,
            },
            now,
            &ManagedProcessRunner::new(repo.clone()),
        );
        assert!(
            matches!(bad_decision, GateDecision::Refuse(GateRefusal::ConeDigestMismatch)),
            "changed_paths-only receipt must be refused with ConeDigestMismatch, got: {bad_decision:?}"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }
}
