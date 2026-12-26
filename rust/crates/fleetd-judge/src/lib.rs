//! Git object ID and artifact tree primitives shared by fab and gates.

use fleetd_infra::crypto::hex_decode_lower;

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
}

/// The artifact evaluated by the gate, which may be a prospective merge tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactTree(pub GitOid);
