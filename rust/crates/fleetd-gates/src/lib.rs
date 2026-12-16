//! Pure qualification for Git-backed artifacts. No receipt format, runner, or landing authority.

/// The duty this crate owns, as PLAN.md names it (the front's ledger and typed refusals read it).
pub const DUTY: &str = "gates, land, Judge, keeper, pushhook";

pub mod bridge;
pub mod bridge_receipts;
pub mod commitguard;
pub mod evalstatus;
pub mod gate;
pub(crate) mod gate_ledger;
pub mod gate_mint;
pub(crate) mod gate_reuse;
pub mod gate_run;
pub mod gate_shards;
pub mod judge;
pub mod keeper;
pub mod land;
pub(crate) mod land_lease;
pub mod pushhook;
pub mod runner;
pub mod watch;

use fleetd_infra::crypto::{hex_decode_lower, hex_encode, sha256};

/// The crate's process-wide memos no duty holds, for the front's heap census: the Judge's blob digests and
/// the land meter/config stat-keyed caches.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = judge::census();
    out.extend(land::lander::caches_census());
    out.extend(land::lander::meter::census());
    out
}

/// A full Git object ID, not a ref, abbreviation, or Git's null OID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitOid(OidBytes);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OidBytes {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl GitOid {
    pub fn from_hex(value: &str) -> Option<Self> {
        if !matches!(value.len(), 40 | 64) || value.bytes().all(|byte| byte == b'0') {
            return None;
        }
        let bytes = hex_decode_lower(value)?;
        let oid = match bytes.as_slice() {
            bytes if value.len() == 40 => OidBytes::Sha1(bytes.try_into().ok()?),
            bytes => OidBytes::Sha256(bytes.try_into().ok()?),
        };
        Some(Self(oid))
    }

    pub fn to_hex(&self) -> String {
        match self.0 {
            OidBytes::Sha1(bytes) => hex_encode(&bytes),
            OidBytes::Sha256(bytes) => hex_encode(&bytes),
        }
    }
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

/// The artifact evaluated by the gate, which may be a prospective merge tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactTree(pub GitOid);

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
pub struct Qualified<'a> {
    scope: &'a Scope,
    receipt_sha256: [u8; 32],
}

impl<'a> Qualified<'a> {
    pub fn scope(&self) -> &'a Scope {
        self.scope
    }

    /// Audit identity of the supplied envelope bytes, not an authentication mechanism.
    pub fn receipt_sha256(&self) -> [u8; 32] {
        self.receipt_sha256
    }
}

/// Compare authenticated claims with a scope independently resolved by the caller.
pub fn qualify<'a>(
    expected: &'a Scope,
    envelope: Option<&[u8]>,
    verifier: &dyn ReceiptVerifier,
) -> Result<Qualified<'a>, Refusal> {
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
        scope: expected,
        receipt_sha256: sha256(&[envelope]),
    })
}

/// Upper bound in seconds (9999-12-31T23:59:59Z) for converting untrusted floats into
/// `Duration` or `SystemTime` without panicking in `Duration::from_secs_f64`, `UNIX_EPOCH + d`,
/// or downstream `Instant::now() + d` / `SystemTime::now() + d`.
pub(crate) const MAX_SAFE_SECS: u64 = 253_402_300_799;

pub(crate) fn safe_duration_secs(secs: f64) -> std::time::Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

pub(crate) fn safe_system_time(epoch_secs: f64) -> std::time::SystemTime {
    fleetd_infra::time::safe_system_time(epoch_secs)
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
