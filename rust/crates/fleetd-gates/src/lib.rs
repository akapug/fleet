//! Pure qualification for Git-backed artifacts. No receipt format, runner, or landing authority.

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "gates, land, Judge, keeper, pushhook";

#[cfg(test)]
#[path = "../../../testsupport/census_row.rs"]
mod census_row;
#[cfg(test)]
#[path = "../../../testsupport/home.rs"]
mod testhome;
// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
pub mod commitguard;
// The hook's stand-in must run with the test-only bare upstream reader.
#[cfg(test)]
#[path = "../tests/commitguard_edit_checks.rs"]
mod commitguard_edit_checks;
pub mod escalation;
pub mod evalstatus;
pub mod gate;
pub(crate) mod gate_ledger;
pub mod gate_mint;
pub(crate) mod gate_reuse;
pub mod gate_run;
pub mod gate_shards;
pub mod land;
pub(crate) mod land_lease;
pub(crate) mod patch_lines;
pub mod pushhook;
pub mod switch_arrivals;
pub mod watch;

use fleetd_infra::crypto::sha256;
use fleetd_judge::{ArtifactTree, GitOid};

/// The crate's process-wide memos no duty holds, for the front's heap census:
/// the land meter/config stat-keyed caches and lifecycle table.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = land::shared::caches_census();
    out.extend(land::meter::census());
    out.push(land::stand::lifecycle_census());
    out
}

/// The registered project and proposed commit. OID syntax alone does not prove object kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    project: String,
    commit: GitOid,
}

impl Candidate {
    pub fn new(project: String, commit: GitOid) -> Option<Self> {
        if project.trim().is_empty() {
            return None;
        }
        Some(Self { project, commit })
    }
}

/// Digest of the exact input cone under the receipt adapter's existing hash contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputCone(pub [u8; 32]);

/// Digest of the resolved gate profile, including any run conditions required by policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile(pub [u8; 32]);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub candidate: Candidate,
    pub artifact: ArtifactTree,
    pub input_cone: InputCone,
    pub profile: Profile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResult {
    Passed,
    Failed,
    Unknown,
}

/// An adapter's projection of authenticated evidence. This type is not a qualification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptClaims {
    pub scope: Scope,
    pub result: RunResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttestationError {
    Untrusted,
    Unproved,
}

/// Configured by the trusted consumer, never selected by the receipt or request.
///
/// Authenticate the supplied envelope under the existing format and authority rules. Project
/// claims only from authenticated evidence bound to this envelope, not from request values or
/// unsigned metadata. Missing or ambiguous bindings (including profile, coverage and run
/// completeness) are `Unproved`. `Passed` means the full profile actually passed.
pub trait ReceiptVerifier {
    fn verify(&self, envelope: &[u8]) -> Result<ReceiptClaims, AttestationError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    Candidate,
    Artifact,
    InputCone,
    Profile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    MissingReceipt,
    Attestation(AttestationError),
    Mismatch(Binding),
    NotPassed(RunResult),
}

/// Proof for this exact scope and envelope, not permission to land or push.
#[derive(Debug, PartialEq, Eq)]
pub struct Qualified {
    receipt_sha256: [u8; 32],
}

impl Qualified {
    /// Audit identity of the supplied envelope bytes, not an authentication mechanism.
    pub fn receipt_sha256(&self) -> [u8; 32] {
        self.receipt_sha256
    }
}

/// Compare authenticated claims with a scope independently resolved by the caller.
pub fn qualify(
    expected: &Scope,
    envelope: Option<&[u8]>,
    verifier: &dyn ReceiptVerifier,
) -> Result<Qualified, Refusal> {
    let envelope = envelope
        .filter(|bytes| !bytes.is_empty())
        .ok_or(Refusal::MissingReceipt)?;
    let claims = verifier.verify(envelope).map_err(Refusal::Attestation)?;
    let actual = claims.scope;
    if actual.candidate != expected.candidate {
        return Err(Refusal::Mismatch(Binding::Candidate));
    }
    if actual.artifact != expected.artifact {
        return Err(Refusal::Mismatch(Binding::Artifact));
    }
    if actual.input_cone != expected.input_cone {
        return Err(Refusal::Mismatch(Binding::InputCone));
    }
    if actual.profile != expected.profile {
        return Err(Refusal::Mismatch(Binding::Profile));
    }
    if claims.result != RunResult::Passed {
        return Err(Refusal::NotPassed(claims.result));
    }
    Ok(Qualified {
        receipt_sha256: sha256(&[envelope]),
    })
}

/// Upper bound in seconds for converting untrusted floats into `Duration` or `SystemTime` without panicking in
/// `Duration::from_secs_f64`, `UNIX_EPOCH + d`, or downstream `Instant::now() + d` / `SystemTime::now() + d`.
pub(crate) const MAX_SAFE_SECS: u64 = 253_402_300_799;

pub(crate) fn safe_duration_secs(secs: f64) -> std::time::Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
