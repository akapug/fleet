//! Capability policy model, `fabd-canon/1` canonical payload hashing, and idempotency validation.

use crate::store::{FabStore, StoreSnapshot};
use crate::{FabConfig, FabError};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json::encode_compact_sorted;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Capabilities scoped to a specific `(project, repo)` (expanded by `"*"`).
pub const REPO_CAPS: &[&str] = &[
    "source.read", "source.write", "source.put", "input.read", "input.write",
    "job.submit", "job.read", "job.cancel", "job.reconcile",
    "worktree.use", "job.land", "agreement.publish", "witness.read", "land.read", "land.write",
];

/// Explicit (non-wildcard) capabilities granted directly to principals.
pub const EXPLICIT_CAPS: &[&str] = &[
    "node.operate", "node.book", "node.pin", "node.power", "node.maintenance", "node.gc", "disk.manage",
    "project.onboard", "room.use",
    "room.share", "grant.share", "record.read", "records.read",
    "state.lease", "witness.put", "witness.write", "config.read", "config.write",
    "job.unsandboxed", "job.user_manager", "job.docker",
];

pub const ADMIN_OPERATOR_CAPS: &[&str] = &[
    "node.operate", "node.book", "node.pin", "node.power", "node.maintenance", "node.gc", "disk.manage",
];

pub const ADMIN_GRANTLESS_REPO_CAPS: &[&str] = &["job.read"];

/// Capabilities that a holder may delegate via `grant.share` / `grant.unshare`.
pub const SHAREABLE_CAPS: &[&str] = &[
    "source.read", "input.read", "job.submit", "job.read", "room.use", "worktree.use",
];

/// Read-only administrative/observability capabilities held by domain admins everywhere.
pub const ADMIN_READ_CAPS: &[&str] = &["status.read", "capacity.read", "node.read", "admin.stats"];

pub const CANON_VERSION_TAG: &str = "fabd-canon/1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEngine {
    idempotency_min_len: usize,
    idempotency_max_len: usize,
}

impl PolicyEngine {
    pub fn new(config: FabConfig) -> Self {
        Self {
            idempotency_min_len: config.idempotency_key_min_len,
            idempotency_max_len: config.idempotency_key_max_len,
        }
    }

    /// Validate an idempotency key: length within `[min, max]` (`8..=128` by default)
    /// and composed solely of printable non-whitespace ASCII (`0x21..=0x7e`).
    pub fn validate_idempotency_key(&self, key: &str) -> Result<(), FabError> {
        let len = key.len();
        if len < self.idempotency_min_len || len > self.idempotency_max_len {
            return Err(FabError::bad_request(format!(
                "idempotency_key length {len} outside allowed range {}..={}",
                self.idempotency_min_len, self.idempotency_max_len
            )));
        }
        if !key.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return Err(FabError::bad_request(
                "idempotency_key must contain only printable ASCII (0x21..=0x7e)",
            ));
        }
        Ok(())
    }

    /// Verify `_credential_stands`: principal must exist and be active (not revoked/deleted).
    pub fn ensure_credential_stands(
        &self,
        store: &dyn FabStore,
        actor: &str,
    ) -> Result<(), FabError> {
        let Some(principal) = store.get_principal(actor) else {
            return Err(FabError::unauthorized(format!(
                "unknown principal '{actor}'"
            )));
        };
        if !principal.active {
            return Err(FabError::unauthorized(format!(
                "principal '{actor}' credential is revoked or inactive"
            )));
        }
        Ok(())
    }

    /// Check whether `actor` holds domain admin privileges.
    pub fn ensure_domain_admin(&self, store: &dyn FabStore, actor: &str) -> Result<(), FabError> {
        self.ensure_credential_stands(store, actor)?;
        let principal = store
            .get_principal(actor)
            .ok_or_else(|| FabError::unauthorized("principal missing"))?;
        if principal.domain_admin {
            return Ok(());
        }
        Err(FabError::forbidden(format!(
            "principal '{actor}' lacks domain admin privilege"
        )))
    }

    fn holds_node_operate(store: &dyn FabStore, actor: &str) -> bool {
        store
            .snapshot()
            .grants
            .iter()
            .any(|g| !g.revoked && g.principal == actor && g.capability == "node.operate")
    }

    pub fn ensure_node_operator(
        &self,
        store: &dyn FabStore,
        actor: &str,
    ) -> Result<(), FabError> {
        self.ensure_credential_stands(store, actor)?;
        let principal = store
            .get_principal(actor)
            .ok_or_else(|| FabError::unauthorized("principal missing"))?;
        if principal.domain_admin || Self::holds_node_operate(store, actor) {
            return Ok(());
        }
        Err(FabError::forbidden(format!(
            "principal '{actor}' lacks domain admin or node.operate privilege"
        )))
    }

    /// Authorize `actor` for `capability` (optionally scoped to `project` / `repo`).
    pub fn authorize(
        &self,
        store: &dyn FabStore,
        actor: &str,
        capability: &str,
        project: Option<&str>,
        repo: Option<&str>,
    ) -> Result<(), FabError> {
        self.ensure_credential_stands(store, actor)?;
        let principal = store
            .get_principal(actor)
            .ok_or_else(|| FabError::unauthorized("principal missing"))?;
        if ADMIN_OPERATOR_CAPS.contains(&capability)
            && (principal.domain_admin || Self::holds_node_operate(store, actor))
        {
            return Ok(());
        }
        if principal.domain_admin && ADMIN_GRANTLESS_REPO_CAPS.contains(&capability) {
            return Ok(());
        }
        if ADMIN_READ_CAPS.contains(&capability) {
            if principal.domain_admin
                || store.principal_has_grant(actor, capability, None, None)
                || store.principal_has_any_grant(actor)
            {
                return Ok(());
            }
        }
        if store.principal_has_grant(actor, capability, project, repo) {
            return Ok(());
        }
        Err(FabError::forbidden(format!(
            "principal '{actor}' lacks capability '{capability}'"
        )))
    }

    pub fn holds_grant(
        &self,
        store: &dyn FabStore,
        actor: &str,
        capability: &str,
        project: Option<&str>,
        repo: Option<&str>,
    ) -> bool {
        self.ensure_credential_stands(store, actor).is_ok()
            && store.principal_has_grant(actor, capability, project, repo)
    }

    pub fn granted_repos(
        &self,
        store: &dyn FabStore,
        actor: &str,
        capability: &str,
        project: &str,
    ) -> Vec<String> {
        if self.ensure_credential_stands(store, actor).is_err() {
            return Vec::new();
        }
        let mut repos: Vec<String> = store
            .snapshot()
            .grants
            .iter()
            .filter(|g| {
                !g.revoked
                    && g.principal == actor
                    && g.capability == capability
                    && g.project.as_deref().is_none_or(|p| p == project)
            })
            .filter_map(|g| g.repo.clone())
            .collect();
        repos.sort();
        repos.dedup();
        repos
    }

    pub(crate) fn authorize_job(
        &self,
        store: &dyn FabStore,
        actor: &str,
        capability: &str,
        job_id: &str,
        request_project: Option<&str>,
    ) -> Result<Option<StoreSnapshot>, FabError> {
        let Some(request_project) = request_project.filter(|p| !p.is_empty()) else {
            self.ensure_credential_stands(store, actor)?;
            return Err(FabError::forbidden("DENIED"));
        };
        let beyond = if store.snapshot().jobs.contains_key(job_id) { None } else { store.job_beyond_snapshot(job_id)? };
        let job = beyond
            .as_ref()
            .unwrap_or(store.snapshot())
            .jobs
            .get(job_id)
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        if request_project != job.project {
            self.ensure_credential_stands(store, actor)?;
            return Err(FabError::forbidden("DENIED"));
        }
        self.authorize(
            store,
            actor,
            capability,
            Some(&job.project),
            Some(&job.repo),
        )?;
        Ok(beyond)
    }

    /// Validate that `capability` is known in the capability taxonomy.
    pub fn is_known_capability(capability: &str) -> bool {
        REPO_CAPS.contains(&capability)
            || EXPLICIT_CAPS.contains(&capability)
            || ADMIN_READ_CAPS.contains(&capability)
    }

    /// Validate that `capability` is shareable via `grant.share`.
    pub fn is_shareable_capability(capability: &str) -> bool {
        SHAREABLE_CAPS.contains(&capability)
    }
}

/// Normalize a JSON value recursively so every object's keys are in deterministic
/// lexicographical UTF-8 byte order (without hand-rolling JSON syntax).
pub fn canonicalize_json(value: &Value) -> Value {
    let mut out = value.clone();
    out.sort_all_objects();
    out
}

/// Compute `fabd-canon/1` compact sorted UTF-8 JSON bytes via `serde_json`.
pub fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>, FabError> {
    encode_compact_sorted(value)
        .map(String::into_bytes)
        .map_err(FabError::from)
}

pub fn op_uses_key_as_idempotency(op: &str, params: &Value) -> bool {
    match op {
        "job.submit" | "job.cancel" | "job.reconcile" | "agreement.publish" | "trunk.declare" => {
            true
        }
        "config.set" => params.get("doc").is_some(),
        _ => false,
    }
}

pub fn extract_idempotency_key<'a>(op: &str, params: &'a Value) -> Option<&'a str> {
    if let Some(k) = params.get("idempotency_key").and_then(Value::as_str) {
        return Some(k);
    }
    if op_uses_key_as_idempotency(op, params) {
        return params.get("key").and_then(Value::as_str);
    }
    None
}

/// Compute the `fabd-canon/1` SHA-256 hex digest of a request payload.
pub fn canonical_payload_hash(op: &str, params: &Value) -> Result<String, FabError> {
    let strip_key = op_uses_key_as_idempotency(op, params);
    let mut stripped = params.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("idempotency_key");
        if strip_key {
            obj.remove("key");
        }
        if op == "job.submit" {
            obj.remove("keep_on_loss");
            obj.remove("attached");
        }
    }
    let envelope = serde_json::json!({
        "v": CANON_VERSION_TAG,
        "op": op,
        "params": stripped,
    });
    let bytes = canonical_json_bytes(&envelope)?;
    Ok(sha256_hex(&bytes))
}
