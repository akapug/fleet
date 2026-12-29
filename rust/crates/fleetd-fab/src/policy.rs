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
    "job.land", "agreement.publish", "witness.read", "land.read", "land.write",
];

/// Explicit (non-wildcard) capabilities granted directly to principals.
pub const EXPLICIT_CAPS: &[&str] = &[
    "node.operate", "node.book", "node.pin", "node.power", "node.maintenance", "node.gc",
    "project.onboard", "settings.write",
    "record.read", "records.read",
    "witness.put", "witness.write", "config.read", "config.write",
    "job.unsandboxed", "job.user_manager", "job.docker", "job.userns",
];

pub const SERVICE_WIDE_CAPS: &[&str] = &["project.onboard", "settings.write", "node.operate"];

pub const ADMIN_OPERATOR_CAPS: &[&str] = &[
    "node.operate", "node.book", "node.pin", "node.power", "node.maintenance", "node.gc",
];

pub const ADMIN_GRANTLESS_REPO_CAPS: &[&str] = &["job.read"];

/// The rights that let a principal land in a repo: either one is enough.
pub const LAND_CAPS: &[&str] = &["job.land", "land.write"];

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

    /// Human-readable actor label: `'actor' (display_name)` when the store holds a distinct
    /// `display_name` (the folder/login name), else `'actor'`.
    pub fn actor_label(store: &dyn FabStore, actor: &str) -> String {
        let display = store
            .get_principal(actor)
            .and_then(|p| p.extra.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|d| !d.is_empty() && *d != actor);
        match display {
            Some(d) => format!("'{actor}' ({d})"),
            None => format!("'{actor}'"),
        }
    }

    /// Who grants fab rights: the non-`root` active domain admin's `display_name` (or name) when
    /// one is enrolled, else `"the fab domain admin"`.
    fn admin_contact(store: &dyn FabStore) -> String {
        store
            .snapshot()
            .principals
            .values()
            .find(|p| p.domain_admin && p.active && p.name != "root")
            .map(|p| {
                let name = p
                    .extra
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(p.name.as_str());
                // No ": " here: the front cuts the command at one.
                format!("@{name} (fab domain admin, a fab login that may be no chat seat; if `fleet dm` finds none, post this refusal in your project's room)")
            })
            .unwrap_or_else(|| "the fab domain admin".to_owned())
    }

    /// High-privilege / owner-only rights: name who decides without printing a ready grant command
    /// and without sending an `[ACT]` DM.
    pub fn is_high_priv_right(cap: &str) -> bool {
        matches!(
            cap,
            "identity.add"
                | "tool_secrets.grant"
                | "job.unsandboxed"
                | "job.docker"
                | "job.userns"
                | "job.user_manager"
        ) || cap.starts_with("judge.")
            || cap.starts_with("custody.")
    }

    /// Actionable grant suffix naming who grants fab rights (active domain admin)
    /// and the exact one-line command (omitted for high-privilege / owner-only rights).
    pub fn grant_hint(
        store: &dyn FabStore,
        actor: &str,
        capability: &str,
        project: Option<&str>,
        repo: Option<&str>,
    ) -> String {
        if Self::is_high_priv_right(capability) {
            return format!(" — ask {} (explicit approval required)", Self::admin_contact(store));
        }
        let mut body = serde_json::json!({"principal": actor, "capability": capability});
        // SQLite `grants.project_id` is NOT NULL (`sqlite_store.rs:1978`), so service-wide caps
        // still require a project id on the grant command.
        let effective_project = project
            .filter(|p| !p.is_empty())
            .or_else(|| {
                SERVICE_WIDE_CAPS.contains(&capability).then(|| {
                    store
                        .snapshot()
                        .projects
                        .keys()
                        .next()
                        .map(String::as_str)
                        .unwrap_or("<project_id>")
                })
            });
        if let Some(p) = effective_project {
            body["project"] = p.into();
        }
        if let Some(r) = repo.filter(|r| !r.is_empty()) {
            body["repo"] = r.into();
        }
        let cmd = format!("fabd admin grant.add {}", crate::node_runner::shell_quote(&body.to_string()));
        format!(" — ask {}: {cmd}", Self::admin_contact(store))
    }

    /// Actionable domain-admin refusal suffix (omits ready grant command for domain-admin privilege).
    pub fn admin_hint(store: &dyn FabStore, _actor: &str) -> String {
        format!(" — ask {} (explicit approval required)", Self::admin_contact(store))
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
            "principal {} lacks domain admin privilege{}",
            Self::actor_label(store, actor),
            Self::admin_hint(store, actor),
        )))
    }

    pub fn holds_service_wide(store: &dyn FabStore, actor: &str, capability: &str) -> bool {
        SERVICE_WIDE_CAPS.contains(&capability)
            && store
                .snapshot()
                .grants
                .iter()
                .any(|g| !g.revoked && g.principal == actor && g.capability == capability)
    }

    /// Whether `actor` holds any non-revoked `node.operate` grant regardless of project or repo scope.
    fn holds_node_operate(store: &dyn FabStore, actor: &str) -> bool {
        Self::holds_service_wide(store, actor, "node.operate")
    }

    /// Whether `actor` holds any non-revoked `settings.write` grant regardless of project or repo scope.
    pub fn holds_settings_write(store: &dyn FabStore, actor: &str) -> bool {
        Self::holds_service_wide(store, actor, "settings.write")
    }

    /// Whether `actor` holds any non-revoked land capability (`job.land` or `land.write`) on `project`.
    pub fn holds_land_on_project(store: &dyn FabStore, actor: &str, project: &str) -> bool {
        store.snapshot().grants.iter().any(|g| {
            !g.revoked
                && g.principal == actor
                && LAND_CAPS.contains(&g.capability.as_str())
                && g.project.as_deref().is_none_or(|p| p == project)
        })
    }

    /// Check whether `actor` may write service-wide fab settings: either a domain admin or any
    /// non-revoked `settings.write` grant. Project-scoped `config.write` NEVER satisfies this.
    pub fn ensure_settings_writer(
        &self,
        store: &dyn FabStore,
        actor: &str,
    ) -> Result<(), FabError> {
        self.ensure_credential_stands(store, actor)?;
        let principal = store
            .get_principal(actor)
            .ok_or_else(|| FabError::unauthorized("principal missing"))?;
        if principal.domain_admin || Self::holds_settings_write(store, actor) {
            return Ok(());
        }
        Err(FabError::forbidden(format!(
            "principal {} lacks domain admin or settings.write privilege{}",
            Self::actor_label(store, actor),
            Self::grant_hint(store, actor, "settings.write", None, None),
        )))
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
            "principal {} lacks domain admin or node.operate privilege{}",
            Self::actor_label(store, actor),
            Self::grant_hint(store, actor, "node.operate", None, None),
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
        if SERVICE_WIDE_CAPS.contains(&capability)
            && project.is_none()
            && repo.is_none()
            && (principal.domain_admin || Self::holds_service_wide(store, actor, capability))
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
        // A project's plain name comes here as often as a missing right does: ids are what the store knows.
        let unknown = project.filter(|&p| !store.snapshot().grants.iter().any(|g| g.active() && g.principal == actor && g.project.as_deref() == Some(p)));
        let label = Self::actor_label(store, actor);
        let hint = Self::grant_hint(store, actor, capability, project, repo);
        Err(FabError::forbidden(match unknown {
            Some(p) => format!("no project '{p}' among those principal {label} may use ('{capability}'): --project takes a project's id (prj_...); \
                without --project it is the project of the folder's remote{hint}"),
            None => format!("principal {label} lacks capability '{capability}'{hint}"),
        }))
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
                g.active()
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
            .ok_or_else(|| FabError::no_job(job_id))?;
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

    /// Whether any standing principal holds a land right on this repo, as `authorize` reads one. Where none does, a land key
    /// cannot be told right from wrong.
    pub fn land_right_held(store: &dyn FabStore, project: &str, repo: &str) -> bool {
        let snap = store.snapshot();
        snap.grants.iter().any(|g| {
            !g.revoked && LAND_CAPS.contains(&g.capability.as_str())
                && g.project.as_deref().is_none_or(|p| p == project) && g.repo.as_deref() == Some(repo)
                && snap.principals.get(&g.principal).is_some_and(|p| p.active)
        })
    }

    /// The registered repos no standing principal may land in, as project/repo.
    pub fn repos_without_land_right(store: &dyn FabStore) -> Vec<String> {
        store.snapshot().repos.values().filter(|r| !Self::land_right_held(store, &r.project, &r.name))
            .map(|r| format!("{}/{}", r.project, r.name)).collect()
    }

    /// Validate that `capability` is known in the capability taxonomy.
    pub fn is_known_capability(capability: &str) -> bool {
        REPO_CAPS.contains(&capability)
            || EXPLICIT_CAPS.contains(&capability)
            || ADMIN_READ_CAPS.contains(&capability)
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
        "config.set" => sets_project_config(params),
        _ => false,
    }
}

/// Whether a config.set writes a project's own config document, whole (`doc`) or one setting of it (`path`), rather than
/// a service-wide key: its `key` is then the idempotency key.
pub fn sets_project_config(params: &Value) -> bool {
    params.get("doc").is_some() || params.get("path").is_some()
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
            // Who a job is for is read from the caller's branches and environment: a branch cut at the same commit
            // changes it, so the same submit under the same key would be refused as another.
            for hint in ["serves", "lane_head", "supersede_key"] {
                obj.remove(hint);
            }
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
