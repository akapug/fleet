//! The Judge of duty 4 and what drives it on a server-owned repository: the evaluator (`judge`), the runner that lays
//! out a snapshot and runs a check in it (`runner`), one destination's land queue (`queue`), and the coordinator that joins
//! them behind fab's land RPCs (`bridge`, its receipts in `bridge_receipts`). It is a crate of its own so that fleetd-fab
//! can serve those RPCs without linking fleetd-gates: a change to the gates then retests nothing of fab's.

pub mod bridge;
pub mod bridge_receipts;
pub mod judge;
pub mod queue;
pub mod runner;

use fleetd_infra::crypto::{hex_decode_lower, hex_encode};

/// The crate's process-wide memo: the Judge's blob digests.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    judge::census()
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

/// The artifact evaluated by the gate, which may be a prospective merge tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactTree(pub GitOid);
