#![forbid(unsafe_code)]
//! Durable transition receipt persistence for `fleetd-judge::bridge::GateLandCoordinator`.
//!
//! Every admitted CAS ref transition is bound to the exact tuple:
//! `(trunk, destination_ref, observed_base, candidate_tree, declaration_version)`
//! and persisted atomically via `fleetd_infra::fs::replace_atomic` before success is
//! acknowledged, enabling idempotent retry reconciliation after a ref move.

use crate::judge::{CheckExecutionRecord, CheckId, GateAdmission, RepoId};
use crate::{ArtifactTree, GitOid};
use fleetd_infra::crypto::{hex_decode_lower, hex_encode};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::json::{decode_strict, encode};
use std::collections::BTreeMap;
use std::path::Path;

const RECEIPT_FILE_MODE: u32 = 0o600;
const RECEIPT_STORE_VERSION: i64 = 1;

/// Exact transition identity binding authorization, CAS ref move, queue slot, and receipt.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TransitionKey {
    pub trunk: String,
    pub destination_ref: String,
    pub observed_base: String,
    pub candidate_tree: String,
    pub declaration_version: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionPhase {
    Prepared,
    Landed,
}

impl TransitionPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Landed => "landed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "prepared" => Some(Self::Prepared),
            "landed" => Some(Self::Landed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedCheckSummary {
    pub check_id: String,
    pub is_behavioral: bool,
    pub command_sha256: String,
    pub tooth_sha256: Option<String>,
    pub positive_exit: i32,
    pub tooth_exit: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedTransitionReceipt {
    pub key: TransitionKey,
    pub tip_oid: String,
    pub attempt: String,
    pub position: usize,
    pub generation: u64,
    pub decision_digest: String,
    pub receipt_sha256: String,
    pub cone_sha256: String,
    pub envelope_timestamp_ms: i64,
    pub repo_id: String,
    pub checks: Vec<PersistedCheckSummary>,
    pub phase: TransitionPhase,
}

impl PersistedTransitionReceipt {
    pub fn from_admission(
        key: TransitionKey,
        admission: &GateAdmission,
        attempt: String,
        position: usize,
        generation: u64,
        phase: TransitionPhase,
    ) -> Self {
        let checks = admission
            .checks
            .iter()
            .map(|c| PersistedCheckSummary {
                check_id: c.check_id.as_str().to_owned(),
                is_behavioral: c.is_behavioral,
                command_sha256: hex_encode(&c.command_sha256),
                tooth_sha256: c.tooth_sha256.as_ref().map(|d| hex_encode(d)),
                positive_exit: c.positive_exit,
                tooth_exit: c.tooth_exit,
            })
            .collect();
        Self {
            key,
            tip_oid: admission.tip.to_hex(),
            attempt,
            position,
            generation,
            decision_digest: hex_encode(&admission.decision_digest),
            receipt_sha256: hex_encode(&admission.receipt_sha256),
            cone_sha256: hex_encode(&admission.cone_sha256),
            envelope_timestamp_ms: admission.envelope_timestamp_ms,
            repo_id: admission.repo_id.as_str().to_owned(),
            checks,
            phase,
        }
    }

    pub fn to_gate_admission(&self) -> Result<GateAdmission, String> {
        let repo_id = RepoId::new(&self.repo_id)
            .ok_or_else(|| format!("persisted receipt has invalid repo_id '{}'", self.repo_id))?;
        let base = GitOid::from_hex(&self.key.observed_base)
            .ok_or_else(|| "persisted receipt has invalid observed_base".to_owned())?;
        let tip = GitOid::from_hex(&self.tip_oid)
            .ok_or_else(|| "persisted receipt has invalid tip_oid".to_owned())?;
        let tree_oid = GitOid::from_hex(&self.key.candidate_tree)
            .ok_or_else(|| "persisted receipt has invalid candidate_tree".to_owned())?;
        let cone_sha256 = decode_32(&self.cone_sha256, "cone_sha256")?;
        let receipt_sha256 = decode_32(&self.receipt_sha256, "receipt_sha256")?;
        let decision_digest = decode_32(&self.decision_digest, "decision_digest")?;
        let mut checks = Vec::with_capacity(self.checks.len());
        for c in &self.checks {
            let check_id = CheckId::new(&c.check_id)
                .ok_or_else(|| format!("persisted receipt has invalid check_id '{}'", c.check_id))?;
            let command_sha256 = decode_32(&c.command_sha256, "command_sha256")?;
            let tooth_sha256 = match &c.tooth_sha256 {
                Some(h) => Some(decode_32(h, "tooth_sha256")?),
                None => None,
            };
            checks.push(CheckExecutionRecord {
                check_id,
                is_behavioral: c.is_behavioral,
                command_sha256,
                tooth_sha256,
                positive_exit: c.positive_exit,
                tooth_exit: c.tooth_exit,
            });
        }
        Ok(GateAdmission {
            repo_id,
            base,
            tip,
            tree: ArtifactTree(tree_oid),
            cone_sha256,
            receipt_sha256,
            envelope_timestamp_ms: self.envelope_timestamp_ms,
            checks,
            decision_digest,
        })
    }
}

use serde_json::{json, Value};

fn req_str(v: &Value, scope: &str, k: &str) -> Result<String, String> {
    v.get(k).and_then(Value::as_str).map(str::to_owned).ok_or_else(|| format!("{scope} missing '{k}'"))
}
fn req_u64(v: &Value, scope: &str, k: &str) -> Result<u64, String> {
    v.get(k).and_then(Value::as_u64).ok_or_else(|| format!("{scope} missing '{k}'"))
}
fn req_i64(v: &Value, scope: &str, k: &str) -> Result<i64, String> {
    v.get(k).and_then(Value::as_i64).ok_or_else(|| format!("{scope} missing '{k}'"))
}

pub fn load_receipts(
    path: &Path,
) -> Result<BTreeMap<TransitionKey, PersistedTransitionReceipt>, String> {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("read receipt store {}: {e}", path.display())),
    };
    if bytes.is_empty() { return Ok(BTreeMap::new()); }
    let root = decode_strict(&bytes).map_err(|e| format!("decode receipt store {}: {e:?}", path.display()))?;
    let items = root.get("receipts").and_then(Value::as_array).ok_or_else(|| "receipt store missing 'receipts' array".to_owned())?;
    let mut map = BTreeMap::new();
    for item in items {
        let key = TransitionKey {
            trunk: req_str(item, "receipt", "trunk")?,
            destination_ref: req_str(item, "receipt", "destination_ref")?,
            observed_base: req_str(item, "receipt", "observed_base")?,
            candidate_tree: req_str(item, "receipt", "candidate_tree")?,
            declaration_version: req_u64(item, "receipt", "declaration_version")?,
        };
        let phase_str = req_str(item, "receipt", "phase")?;
        let phase = TransitionPhase::parse(&phase_str).ok_or_else(|| format!("invalid receipt phase '{phase_str}'"))?;
        let checks_arr = item.get("checks").and_then(Value::as_array).ok_or_else(|| "receipt missing 'checks'".to_owned())?;
        let mut checks = Vec::with_capacity(checks_arr.len());
        for c in checks_arr {
            let positive_exit = i32::try_from(req_i64(c, "check", "positive_exit")?)
                .map_err(|_| "check 'positive_exit' out of i32 range".to_owned())?;
            let tooth_exit = match c.get("tooth_exit") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .ok_or_else(|| "check 'tooth_exit' out of i32 range".to_owned())?,
                ),
            };
            checks.push(PersistedCheckSummary {
                check_id: req_str(c, "check", "check_id")?,
                is_behavioral: c.get("is_behavioral").and_then(Value::as_bool).unwrap_or(false),
                command_sha256: req_str(c, "check", "command_sha256")?,
                tooth_sha256: c.get("tooth_sha256").and_then(Value::as_str).map(str::to_owned),
                positive_exit,
                tooth_exit,
            });
        }
        let position = usize::try_from(req_u64(item, "receipt", "position")?)
            .map_err(|_| "receipt 'position' out of usize range".to_owned())?;
        let rec = PersistedTransitionReceipt {
            key: key.clone(),
            tip_oid: req_str(item, "receipt", "tip_oid")?,
            attempt: req_str(item, "receipt", "attempt")?,
            position,
            generation: req_u64(item, "receipt", "generation")?,
            decision_digest: req_str(item, "receipt", "decision_digest")?,
            receipt_sha256: req_str(item, "receipt", "receipt_sha256")?,
            cone_sha256: req_str(item, "receipt", "cone_sha256")?,
            envelope_timestamp_ms: req_i64(item, "receipt", "envelope_timestamp_ms")?,
            repo_id: req_str(item, "receipt", "repo_id")?,
            checks,
            phase,
        };
        map.insert(key, rec);
    }
    Ok(map)
}

pub fn save_receipts(
    path: &Path,
    receipts: &BTreeMap<TransitionKey, PersistedTransitionReceipt>,
) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let arr: Vec<Value> = receipts.values().map(|r| {
        let checks: Vec<Value> = r.checks.iter().map(|c| {
            let mut co = json!({"check_id": c.check_id, "is_behavioral": c.is_behavioral, "command_sha256": c.command_sha256, "positive_exit": c.positive_exit});
            if let Some(t) = &c.tooth_sha256 { co["tooth_sha256"] = t.clone().into(); }
            if let Some(te) = c.tooth_exit { co["tooth_exit"] = te.into(); }
            co
        }).collect();
        json!({
            "trunk": r.key.trunk, "destination_ref": r.key.destination_ref, "observed_base": r.key.observed_base,
            "candidate_tree": r.key.candidate_tree, "declaration_version": r.key.declaration_version,
            "tip_oid": r.tip_oid, "attempt": r.attempt, "position": r.position as u64, "generation": r.generation,
            "decision_digest": r.decision_digest, "receipt_sha256": r.receipt_sha256, "cone_sha256": r.cone_sha256,
            "envelope_timestamp_ms": r.envelope_timestamp_ms, "repo_id": r.repo_id, "phase": r.phase.as_str(), "checks": checks,
        })
    }).collect();
    let bytes = encode(&json!({"version": RECEIPT_STORE_VERSION, "receipts": arr}))
        .map_err(|e| format!("encode receipt store: {e}"))?;
    replace_atomic(path, &bytes, ReplaceOptions { mode: RECEIPT_FILE_MODE })
        .map_err(|e| format!("persist receipt store {}: {e}", path.display()))
}

fn decode_32(hex: &str, name: &str) -> Result<[u8; 32], String> {
    let bytes = hex_decode_lower(hex).ok_or_else(|| format!("invalid hex in '{name}'"))?;
    bytes
        .try_into()
        .map_err(|_| format!("'{name}' must be 32 bytes"))
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn load_receipts_refuses_dangling_symlink_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-receipts-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let link = dir.join("receipts.json");
        symlink(dir.join("missing-target.json"), &link).expect("create dangling symlink");
        let res = load_receipts(&link);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "load_receipts failed open on dangling symlink: {res:?}");
    }

    #[test]
    fn load_receipts_refuses_truncating_exit_code() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-receipts-trunc-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("receipts.json");
        let sha = "a".repeat(40);
        let hash64 = "b".repeat(64);
        let payload = json!({
            "version": 1,
            "receipts": [{
                "trunk": "main",
                "destination_ref": "refs/heads/main",
                "observed_base": sha,
                "candidate_tree": sha,
                "declaration_version": 1,
                "tip_oid": sha,
                "attempt": "att-1",
                "position": 0,
                "generation": 0,
                "decision_digest": hash64,
                "receipt_sha256": hash64,
                "cone_sha256": hash64,
                "envelope_timestamp_ms": 1_700_000_000_000_i64,
                "repo_id": "repo/one",
                "phase": "landed",
                "checks": [{
                    "check_id": "c1",
                    "is_behavioral": false,
                    "command_sha256": hash64,
                    "positive_exit": 4_294_967_296_i64
                }]
            }]
        });
        std::fs::write(&path, payload.to_string()).expect("write receipt store");
        let res = load_receipts(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "load_receipts silently truncated 2^32 positive_exit to 0: {res:?}");
    }

    #[test]
    fn command_and_tooth_sha256_survive_the_receipt_round_trip() {
        // The bridge carries command_sha256 and tooth_sha256 through the receipt store
        // (from_admission -> save_receipts -> load_receipts -> to_gate_admission). This test
        // proves those digests survive the full round-trip unchanged, so a receipt that loads
        // back still binds the exact check command and tooth bytes that were admitted.
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-receipts-sha256-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let path = dir.join("receipts.json");

        let repo_id = RepoId::new("repo/one").expect("valid repo_id");
        let base = GitOid::from_hex(&"a".repeat(40)).expect("valid base oid");
        let tip = GitOid::from_hex(&"b".repeat(40)).expect("valid tip oid");
        let tree = ArtifactTree(GitOid::from_hex(&"c".repeat(40)).expect("valid tree oid"));
        let cone_sha256 = [0x11u8; 32];
        let receipt_sha256 = [0x22u8; 32];
        let decision_digest = [0x33u8; 32];
        let command_sha256 = [0x44u8; 32];
        let tooth_sha256 = [0x55u8; 32];

        let key = TransitionKey {
            trunk: "main".to_owned(),
            destination_ref: "refs/heads/main".to_owned(),
            observed_base: base.to_hex(),
            candidate_tree: tree.0.to_hex(),
            declaration_version: 1,
        };
        let admission = GateAdmission {
            repo_id,
            base,
            tip,
            tree,
            cone_sha256,
            receipt_sha256,
            envelope_timestamp_ms: 1_700_000_000_000,
            checks: vec![CheckExecutionRecord {
                check_id: CheckId::new("c1").expect("valid check_id"),
                is_behavioral: true,
                command_sha256,
                tooth_sha256: Some(tooth_sha256),
                positive_exit: 0,
                tooth_exit: Some(0),
            }],
            decision_digest,
        };

        let receipt = PersistedTransitionReceipt::from_admission(
            key.clone(),
            &admission,
            "att-1".to_owned(),
            0,
            0,
            TransitionPhase::Landed,
        );
        let mut store = BTreeMap::new();
        store.insert(key, receipt);
        save_receipts(&path, &store).expect("save receipts");

        let loaded = load_receipts(&path).expect("load receipts");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(loaded.len(), 1, "receipt store lost the receipt: {loaded:?}");
        let rec = loaded.values().next().expect("one receipt");
        let restored = rec.to_gate_admission().expect("to_gate_admission");

        assert_eq!(restored.checks.len(), 1, "receipt lost its check: {restored:?}");
        let check = &restored.checks[0];
        assert_eq!(
            check.command_sha256, command_sha256,
            "command_sha256 did not survive the receipt round-trip"
        );
        assert_eq!(
            check.tooth_sha256,
            Some(tooth_sha256),
            "tooth_sha256 did not survive the receipt round-trip"
        );
        assert_eq!(check.check_id.as_str(), "c1");
        assert!(check.is_behavioral);
        assert_eq!(check.positive_exit, 0);
        assert_eq!(check.tooth_exit, Some(0));
    }
}
