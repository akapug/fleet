#![forbid(unsafe_code)]
//! Production Duty 4 `LandBridge` adapter connecting `fleetd-fab` RPCs (including
//! commandless `job.submit kind=LAND` from kept Go `fabc`) to
//! `fleetd-gates::bridge::GateLandCoordinator`.

use crate::policy::canonical_json_bytes;
use crate::sqlite_store::GEN3_DB_FILE_NAME;
use crate::{base64_encode, ErrorCode, FabError, LandBridge};
use fleetd_gates::bridge::{
    CoordinatorError, GateLandCoordinator, LandProposalOutcome, LandProposalRequest, LandReceipt,
    PrMergeRequest, PrReview, PullRequestRecord, TrunkDeclaration, DEFAULT_TARGET_REF,
};
use fleetd_gates::judge::{
    CheckId, CheckKind, CommandSpec, ConePath, GateCheckSpec, GateConfig, GateRefusal, RepoId,
    StaticContractSpec, ToothSpec,
};
use fleetd_infra::crypto::{
    base64_decode, ed25519_verify, hex_decode_lower, hex_encode, sha256, sha256_hex, sha512,
};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::json::decode_strict;
use fleetd_infra::time::UtcTimestamp;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_AGREEMENT_MAX_RECORD_BYTES: usize = 16_384;
const AGREEMENT_DELTA_ALGORITHM: &str = "git-diff-binary-full-index-no-renames-v1";
const AGREEMENT_BASE_FIELDS: [&str; 13] = [
    "v", "domain", "agreement_id", "version", "state", "project", "repo", "tip", "tree", "seats",
    "authors", "room", "issued_at",
];
const AGREEMENT_PATCH_FIELDS: [&str; 9] = [
    "binding", "target_ref", "base", "base_tree", "delta_algorithm", "delta_sha256", "patch_id",
    "files", "scope_digest",
];

type AgreementRecordKey = (String, String, String, String, u64);

#[derive(Default)]
struct AgreementRecordStore {
    signers: BTreeMap<(String, String), String>,
    records: BTreeMap<AgreementRecordKey, String>,
}

/// Production `LandBridge` backed by Duty 4's `GateLandCoordinator`.
pub struct GateLandBridge {
    coordinator: Arc<GateLandCoordinator>,
    sqlite_path: Option<PathBuf>,
    agreement_store: Mutex<AgreementRecordStore>,
}

impl Default for GateLandBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl GateLandBridge {
    pub fn new() -> Self {
        Self {
            coordinator: Arc::new(GateLandCoordinator::new()),
            sqlite_path: None,
            agreement_store: Mutex::new(AgreementRecordStore::default()),
        }
    }

    pub fn with_config(config: GateConfig) -> Self {
        Self {
            coordinator: Arc::new(GateLandCoordinator::with_config(config)),
            sqlite_path: None,
            agreement_store: Mutex::new(AgreementRecordStore::default()),
        }
    }

    pub fn with_receipt_store(receipt_store_path: PathBuf) -> Result<Self, FabError> {
        let sqlite_path = receipt_store_path
            .parent()
            .map(|dir| dir.join(GEN3_DB_FILE_NAME));
        let coordinator =
            GateLandCoordinator::with_receipt_store(GateConfig::default(), receipt_store_path)
                .map_err(map_coordinator_error)?;
        Ok(Self {
            coordinator: Arc::new(coordinator),
            sqlite_path,
            agreement_store: Mutex::new(AgreementRecordStore::default()),
        })
    }

    pub fn coordinator(&self) -> Arc<GateLandCoordinator> {
        Arc::clone(&self.coordinator)
    }
}

impl LandBridge for GateLandBridge {
    fn handle(&self, op: &str, actor: &str, params: &Value) -> Result<Value, FabError> {
        self.handle_bound(op, actor, params, None, None)
    }

    fn handle_bound(
        &self,
        op: &str,
        actor: &str,
        params: &Value,
        expected_declaration_version: Option<u64>,
        expected_scope: Option<(String, String)>,
    ) -> Result<Value, FabError> {
        match op {
            "trunk.declare" => self.op_trunk_declare(params),
            "admin.agreement.catalog.approve" => self.op_catalog_approve(params),
            "admin.agreement.signer.add" => self.op_signer_add(params),
            "admin.agreement.signer.revoke" => self.op_signer_revoke(params),
            "agreement.publish" => self.op_agreement_publish(params, expected_scope),
            "land.propose" | "land.resume" => self.op_land_propose(
                actor,
                params,
                expected_declaration_version,
                expected_scope,
            ),
            "land.status" => self.op_land_status(params),
            "land.log" => self.op_land_log(params),
            "select.inspect" => self.op_select_inspect(params),
            "modules.list" => self.op_modules_list(),
            "patch.preview" => self.op_patch_preview(params),
            "pr.open" => self.op_pr_open(actor, params),
            "pr.reviews" => self.op_pr_reviews(actor, params),
            "pr.merge" => {
                self.op_pr_merge(actor, params, expected_declaration_version, expected_scope)
            }
            other => Err(FabError::bad_request(format!(
                "unknown Duty 4 land op '{other}'"
            ))),
        }
    }

    fn trunk_scope(&self, trunk: &str) -> Option<(String, String)> {
        self.coordinator.trunk_scope(trunk).ok()
    }

    fn trunk_scope_version(&self, trunk: &str) -> Option<(String, String, u64)> {
        self.coordinator.trunk_scope_binding(trunk).ok()
    }

    fn submit_land_job(
        &self,
        actor: &str,
        project: &str,
        repo: &str,
        tip: &str,
        attempt: &str,
        source_bare_path: Option<PathBuf>,
        params: &Value,
    ) -> Result<Value, FabError> {
        let (trunk, observed_version) = match params.get("trunk").and_then(Value::as_str) {
            Some(t) if !t.trim().is_empty() => {
                let (_, _, ver) = self
                    .coordinator
                    .trunk_scope_binding(t)
                    .map_err(map_coordinator_error)?;
                (t.to_owned(), Some(ver))
            }
            _ => self
                .coordinator
                .find_trunk_for_repo_binding(project, repo)
                .map_err(map_coordinator_error)?
                .map(|(t, v)| (t, Some(v)))
                .ok_or_else(|| {
                    FabError::not_found(format!(
                        "no trunk declared for project '{project}' repo '{repo}'"
                    ))
                })?,
        };
        let expected_declaration_version =
            merge_declaration_version(params, observed_version)?;

        let receipt = if params.get("envelope_json").is_some() || params.get("envelope_hex").is_some()
        {
            let key_id = req_str(params, "key_id")?.to_owned();
            let envelope_bytes = parse_envelope_bytes(params)?;
            LandReceipt::Provided {
                key_id,
                envelope_bytes,
            }
        } else {
            LandReceipt::ServerJudge
        };

        let expected_base_ref = opt_str(params, "base_ref").map(str::to_owned);
        let now = parse_now_timestamp(params)?;

        let outcome = self
            .coordinator
            .propose_land(
                actor,
                LandProposalRequest {
                    trunk,
                    expected_base_ref,
                    expected_declaration_version,
                    expected_scope: Some((project.to_owned(), repo.to_owned())),
                    tip_ref: tip.to_owned(),
                    receipt,
                    now,
                    attempt: attempt.to_owned(),
                    source_bare_path,
                },
            )
            .map_err(map_coordinator_error)?;

        Ok(outcome_json(&outcome))
    }
}

impl GateLandBridge {
    fn op_trunk_declare(&self, params: &Value) -> Result<Value, FabError> {
        let (trunk, repo_id_str, repo_path_str) = (req_str(params, "trunk")?, req_str(params, "repo_id")?, req_str(params, "repo_path")?);
        let repo_id = RepoId::new(repo_id_str).ok_or_else(|| FabError::bad_request("invalid repo_id"))?;
        let (default_proj, default_repo) = repo_id_str.split_once('/').unwrap_or((repo_id_str, repo_id_str));
        let project = opt_str(params, "project").unwrap_or(default_proj).to_owned();
        let repo = opt_str(params, "repo").unwrap_or(default_repo).to_owned();
        let target_ref = opt_str(params, "target_ref").unwrap_or(DEFAULT_TARGET_REF).to_owned();
        let declaration_version = self.coordinator.declare_trunk(TrunkDeclaration { trunk: trunk.to_owned(), project: project.clone(), repo: repo.clone(), repo_id, repo_path: PathBuf::from(repo_path_str), target_ref: target_ref.clone() }).map_err(map_coordinator_error)?;
        if let Some(approved_val) = params.get("approved_checks").and_then(Value::as_array).filter(|a| !a.is_empty()) {
            let checks = approved_val.iter().map(parse_check_spec).collect::<Result<Vec<_>, _>>()?;
            self.coordinator.approve_check_catalog(trunk, checks, false).map_err(map_coordinator_error)?;
        }
        Ok(json!({ "declared": true, "trunk": trunk, "project": project, "repo": repo, "repo_id": repo_id_str, "repo_path": repo_path_str, "target_ref": target_ref, "declaration_version": declaration_version }))
    }

    fn op_catalog_approve(&self, params: &Value) -> Result<Value, FabError> {
        let trunk = req_str(params, "trunk")?;
        let checks = parse_check_specs(params, "checks", "checks array is required")?;
        let replace = params
            .get("replace")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let approved_count = self
            .coordinator
            .approve_check_catalog(trunk, checks, replace)
            .map_err(map_coordinator_error)?;
        Ok(json!({
            "approved": true,
            "trunk": trunk,
            "approved_check_count": approved_count,
        }))
    }

    fn op_signer_add(&self, params: &Value) -> Result<Value, FabError> {
        if params.get("key_id").is_none()
            && params.get("verifying_key_hex").is_none()
            && (params.get("name").is_some() || params.get("public_key").is_some())
        {
            return self.op_ssh_signer_add(params);
        }
        let key_id = req_str(params, "key_id")?;
        let vk_hex = req_str(params, "verifying_key_hex")?;
        let vk_bytes = hex_decode_lower(vk_hex)
            .ok_or_else(|| FabError::bad_request("verifying_key_hex must be lowercase hex"))?;
        let vk: [u8; 32] = vk_bytes
            .try_into()
            .map_err(|_| FabError::bad_request("verifying_key_hex must decode to 32 bytes"))?;
        self.coordinator
            .add_signer(key_id, vk)
            .map_err(map_coordinator_error)?;
        Ok(json!({
            "added": true,
            "key_id": key_id,
        }))
    }

    fn op_signer_revoke(&self, params: &Value) -> Result<Value, FabError> {
        if params.get("key_id").is_none()
            && params.get("seat").is_none()
            && params.get("name").is_some()
        {
            return self.op_ssh_signer_revoke(params);
        }
        if let Some(key_id) = params
            .get("key_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.coordinator
                .revoke_signer(key_id)
                .map_err(map_coordinator_error)?;
            return Ok(json!({
                "revoked": true,
                "key_id": key_id,
            }));
        }
        let seat = req_str(params, "seat")?;
        let revoked = self.coordinator.revoke_signer(seat).is_ok();
        Ok(json!({
            "revoked": revoked,
            "seat": seat,
        }))
    }

    fn op_agreement_publish(
        &self,
        params: &Value,
        expected_scope: Option<(String, String)>,
    ) -> Result<Value, FabError> {
        if params.get("trunk").is_none()
            && (params.get("record").is_some() || params.get("signature").is_some())
        {
            return self.op_agreement_publish_record(params, expected_scope);
        }
        let trunk = req_str(params, "trunk")?;
        let count = if let Some(ids_val) = params.get("check_ids").and_then(Value::as_array) {
            let mut ids = Vec::with_capacity(ids_val.len());
            for item in ids_val {
                let s = item
                    .as_str()
                    .ok_or_else(|| FabError::bad_request("check_ids entries must be strings"))?;
                let id = CheckId::new(s)
                    .ok_or_else(|| FabError::bad_request(format!("invalid check id '{s}'")))?;
                ids.push(id);
            }
            self.coordinator
                .publish_agreement_by_ids(trunk, ids)
                .map_err(map_coordinator_error)?
        } else {
            let checks = parse_check_specs(params, "checks", "checks or check_ids array is required")?;
            self.coordinator
                .publish_agreement(trunk, checks)
                .map_err(map_coordinator_error)?
        };
        Ok(json!({
            "published": true,
            "trunk": trunk,
            "check_count": count,
        }))
    }

    fn open_sqlite(&self) -> Result<Option<Connection>, FabError> {
        let Some(path) = self.sqlite_path.as_deref().filter(|p| p.is_file()) else {
            return Ok(None);
        };
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| FabError::internal(format!("cannot open {}: {e}", path.display())))?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(sql_err("busy_timeout"))?;
        conn.execute_batch("PRAGMA foreign_keys = ON").map_err(sql_err("foreign_keys pragma"))?;
        Ok(Some(conn))
    }

    fn lock_agreement_store(&self) -> Result<MutexGuard<'_, AgreementRecordStore>, FabError> {
        self.agreement_store
            .lock()
            .map_err(|_| FabError::internal("agreement store lock poisoned"))
    }

    fn op_ssh_signer_add(&self, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| is_agreement_word(s))
            .ok_or_else(|| FabError::new(ErrorCode::Invalid, "name"))?;
        let raw_key = params
            .get("public_key")
            .and_then(Value::as_str)
            .ok_or_else(|| FabError::new(ErrorCode::Invalid, "public_key must be one ssh-ed25519 key"))?;
        let public_key = clean_ssh_public_key(raw_key)?;
        if let Some(conn) = self.open_sqlite()? {
            let project_id = lookup_project_id(&conn, project)?;
            conn.execute(
                "INSERT OR REPLACE INTO agreement_signers (project_id, name, public_key, added_at, revoked_at) VALUES (?1, ?2, ?3, ?4, NULL)",
                params![project_id, name, public_key, now_unix_secs()],
            )
            .map_err(sql_err("insert"))?;
        } else {
            self.lock_agreement_store()?
                .signers
                .insert((project.to_owned(), name.to_owned()), public_key);
        }
        Ok(json!({ "signer": name }))
    }

    fn op_ssh_signer_revoke(&self, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let revoked = if let Some(conn) = self.open_sqlite()? {
            let project_id = lookup_project_id(&conn, project)?;
            conn.execute(
                "UPDATE agreement_signers SET revoked_at = ?1 WHERE project_id = ?2 AND name = ?3 AND revoked_at IS NULL",
                params![now_unix_secs(), project_id, name],
            )
            .map_err(sql_err("update"))?
        } else {
            usize::from(
                self.lock_agreement_store()?
                    .signers
                    .remove(&(project.to_owned(), name.to_owned()))
                    .is_some(),
            )
        };
        Ok(json!({ "revoked": revoked }))
    }

    fn op_agreement_publish_record(
        &self,
        params: &Value,
        expected_scope: Option<(String, String)>,
    ) -> Result<Value, FabError> {
        let (Some(text), Some(signature)) = (
            params.get("record").and_then(Value::as_str),
            params.get("signature").and_then(Value::as_str),
        ) else {
            return Err(FabError::new(ErrorCode::Invalid, "record and signature must be strings"));
        };
        if text.len() > DEFAULT_AGREEMENT_MAX_RECORD_BYTES {
            return Err(FabError::new(ErrorCode::TooLarge, "agreement.max_record_bytes"));
        }
        let (req_project, req_repo) = match expected_scope {
            Some((p, r)) if !p.trim().is_empty() && !r.trim().is_empty() => (p, r),
            _ => (req_str(params, "project")?.to_owned(), req_str(params, "repo")?.to_owned()),
        };
        let doc = parse_agreement_record(text)?;
        let digest = sha256_hex(text.as_bytes());
        let namespace = format!("fabd-agreement/{}", doc.version_tag);
        let replayed = if let Some(conn) = self.open_sqlite()? {
            let (project_id, repo_id, display_project, display_repo): (String, String, String, String) = conn
                .query_row(
                    "SELECT p.project_id, r.repo_id, p.display_name, r.display_name \
                     FROM repos r JOIN projects p ON p.project_id = r.project_id \
                     WHERE (p.project_id = ?1 OR p.display_name = ?1) \
                       AND (r.repo_id = ?2 OR r.display_name = ?2) \
                     LIMIT 1",
                    params![req_project, req_repo],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(sql_err("query"))?
                .ok_or_else(|| FabError::not_found(format!("unknown scope '{req_project}/{req_repo}'")))?;
            let matches_display = doc.project == display_project && doc.repo == display_repo;
            let matches_ids = doc.project == project_id && doc.repo == repo_id;
            if !matches_display && !matches_ids {
                return Err(record_invalid(format!(
                    "the record names {}/{}, and this is {display_project}/{display_repo}",
                    doc.project, doc.repo
                )));
            }
            let signers: Vec<(String, String)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT name, public_key FROM agreement_signers \
                         WHERE project_id = ?1 AND revoked_at IS NULL ORDER BY name",
                    )
                    .map_err(sql_err("prepare"))?;
                let rows = stmt
                    .query_map(params![project_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(sql_err("query"))?;
                rows.collect::<Result<Vec<_>, _>>().map_err(sql_err("row"))?
            };
            let signer = verify_agreement_signature(text, signature, &signers, &namespace)?;
            let version_i64 = i64::try_from(doc.version)
                .map_err(|_| record_invalid("version exceeds supported range"))?;
            let held: Option<String> = conn
                .query_row(
                    "SELECT record_hash FROM agreements \
                     WHERE project_id = ?1 AND repo_id = ?2 AND domain = ?3 AND agreement_id = ?4 AND version = ?5",
                    params![project_id, repo_id, doc.domain, doc.agreement_id, version_i64],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err("query"))?;
            match held {
                Some(existing_hash) if existing_hash != digest => {
                    return Err(agreement_conflict(&doc.agreement_id, doc.version));
                }
                Some(_) => true,
                None => {
                    let mut seats = doc.seats;
                    seats.sort();
                    let mut authors = doc.authors;
                    authors.sort();
                    let (seats_json, authors_json) =
                        (serde_json::to_string(&seats)?, serde_json::to_string(&authors)?);
                    conn.execute(
                        "INSERT INTO agreements VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                        params![
                            project_id, repo_id, doc.domain, doc.agreement_id, version_i64,
                            doc.state, doc.tip, doc.tree, seats_json, authors_json, signer,
                            digest, text.as_bytes(), signature.as_bytes(), now_unix_secs(),
                        ],
                    )
                    .map_err(sql_err("insert"))?;
                    false
                }
            }
        } else {
            if doc.project != req_project || doc.repo != req_repo {
                return Err(record_invalid(format!(
                    "the record names {}/{}, and this is {req_project}/{req_repo}",
                    doc.project, doc.repo
                )));
            }
            let signers: Vec<(String, String)> = self
                .lock_agreement_store()?
                .signers
                .iter()
                .filter(|((p, _), _)| p == &req_project)
                .map(|((_, name), pk)| (name.clone(), pk.clone()))
                .collect();
            let _signer = verify_agreement_signature(text, signature, &signers, &namespace)?;
            let key = (req_project, req_repo, doc.domain.clone(), doc.agreement_id.clone(), doc.version);
            let mut guard = self.lock_agreement_store()?;
            match guard.records.get(&key) {
                Some(existing_hash) if existing_hash != &digest => {
                    return Err(agreement_conflict(&doc.agreement_id, doc.version));
                }
                Some(_) => true,
                None => {
                    guard.records.insert(key, digest.clone());
                    false
                }
            }
        };
        Ok(json!({
            "replayed": replayed,
            "state": doc.state,
            "tip": doc.tip,
            "agreement_ref": {
                "domain": doc.domain,
                "id": doc.agreement_id,
                "version": doc.version,
                "hash": digest,
            },
        }))
    }

    fn op_land_propose(&self, actor: &str, params: &Value, expected_declaration_version: Option<u64>, expected_scope: Option<(String, String)>) -> Result<Value, FabError> {
        if let (Some(chat_dir), Some(room)) = (params.get("chat_dir").and_then(Value::as_str), params.get("room").and_then(Value::as_str)) {
            let holds = read_room_holds(Path::new(chat_dir), room).map_err(|e| FabError::internal(format!("CHECK_BROKEN: {e}")))?;
            if evaluate_room_holds(&holds) { return Err(FabError::conflict("CHECK_BROKEN: blocking room hold prevents land")); }
        }
        let trunk = req_str(params, "trunk")?.to_owned();
        let expected_base_ref = opt_str(params, "base_ref").map(str::to_owned);
        let expected_declaration_version = merge_declaration_version(params, expected_declaration_version)?;
        let tip_ref = opt_str(params, "tip_ref")
            .or_else(|| opt_str(params, "tip"))
            .ok_or_else(|| FabError::bad_request("missing required string field 'tip_ref'"))?
            .to_owned();
        let key_id = req_str(params, "key_id")?.to_owned();
        let envelope_bytes = parse_envelope_bytes(params)?;
        let now = parse_now_timestamp(params)?;
        let attempt = params.get("attempt").and_then(Value::as_str).unwrap_or("default").to_owned();
        let outcome = self
            .coordinator
            .propose_land(
                actor,
                LandProposalRequest {
                    trunk,
                    expected_base_ref,
                    expected_declaration_version,
                    expected_scope,
                    tip_ref,
                    receipt: LandReceipt::Provided {
                        key_id,
                        envelope_bytes,
                    },
                    now,
                    attempt,
                    source_bare_path: None,
                },
            )
            .map_err(map_coordinator_error)?;
        Ok(outcome_json(&outcome))
    }

    fn op_land_status(&self, params: &Value) -> Result<Value, FabError> {
        let trunk = req_str(params, "trunk")?;
        let report = self
            .coordinator
            .land_status(trunk)
            .map_err(map_coordinator_error)?;
        let slots: Vec<Value> = report
            .slots
            .iter()
            .map(|s| {
                json!({
                    "tip": s.tip,
                    "attempt": s.attempt,
                    "position": s.position,
                    "generation": s.generation,
                    "terminal": s.terminal,
                })
            })
            .collect();
        Ok(json!({
            "trunk": report.trunk,
            "project": report.project,
            "repo": report.repo,
            "repo_id": report.repo_id,
            "repo_path": report.repo_path,
            "target_ref": report.target_ref,
            "declaration_version": report.declaration_version,
            "current_oid": report.current_oid,
            "approved_check_count": report.approved_check_count,
            "check_count": report.check_count,
            "signer_count": report.signer_count,
            "waiting_count": report.waiting_count,
            "total_slots": report.total_slots,
            "slots": slots,
        }))
    }

    fn op_land_log(&self, params: &Value) -> Result<Value, FabError> {
        let trunk = opt_str(params, "trunk");
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
        let entries = self.coordinator.land_log(trunk, limit).map_err(map_coordinator_error)?;
        let rows: Vec<Value> = entries
            .iter()
            .map(|e| {
                json!({
                    "seq": e.seq,
                    "trunk": e.trunk,
                    "target_ref": e.target_ref,
                    "actor": e.actor,
                    "base_ref": e.base_ref,
                    "tip_ref": e.tip_ref,
                    "candidate_tree": e.candidate_tree,
                    "declaration_version": e.declaration_version,
                    "admitted": e.admitted,
                    "decision_digest": e.decision_digest,
                    "refusal": e.refusal,
                })
            })
            .collect();
        Ok(json!({ "entries": rows, "count": rows.len() }))
    }

    fn op_select_inspect(&self, params: &Value) -> Result<Value, FabError> {
        let (trunk, base_ref, tip_ref) = (req_str(params, "trunk")?, opt_str(params, "base_ref"), req_str(params, "tip_ref")?);
        let report = self.coordinator.inspect_select(trunk, base_ref, tip_ref).map_err(map_coordinator_error)?;
        Ok(json!({
            "trunk": report.trunk,
            "repo_id": report.repo_id,
            "target_ref": report.target_ref,
            "base": report.base,
            "tip": report.tip,
            "tree": report.tree,
            "cone_sha256": report.cone_sha256,
            "changed_paths": report.changed_paths,
            "selected_checks": report.selected_checks,
        }))
    }

    fn op_modules_list(&self) -> Result<Value, FabError> {
        let report = self
            .coordinator
            .list_modules()
            .map_err(map_coordinator_error)?;
        let modules: Vec<Value> = report
            .modules
            .iter()
            .map(|m| {
                json!({
                    "trunk": m.trunk,
                    "project": m.project,
                    "repo": m.repo,
                    "repo_id": m.repo_id,
                    "repo_path": m.repo_path,
                    "target_ref": m.target_ref,
                    "declaration_version": m.declaration_version,
                    "approved_checks": m.approved_checks,
                    "checks": m.checks,
                })
            })
            .collect();
        Ok(json!({
            "modules": modules,
            "active_signers": report.active_signers,
        }))
    }

    fn op_patch_preview(&self, params: &Value) -> Result<Value, FabError> {
        let (trunk, base_ref, tip_ref) = (req_str(params, "trunk")?, opt_str(params, "base_ref"), req_str(params, "tip_ref")?);
        let snap = self.coordinator.preview_patch(trunk, base_ref, tip_ref).map_err(map_coordinator_error)?;
        let changed_paths: Vec<&str> = snap.cone.changed_paths.iter().map(|p| p.as_str()).collect();
        Ok(json!({
            "trunk": trunk,
            "repo_id": snap.repo_id.as_str(),
            "base": snap.base.to_hex(),
            "tip": snap.tip.to_hex(),
            "tree": snap.tree.0.to_hex(),
            "cone_sha256": snap.cone.cone_sha256_hex(),
            "changed_paths": changed_paths,
            "blob_count": snap.cone.blobs.len(),
        }))
    }

    fn op_pr_open(&self, actor: &str, params: &Value) -> Result<Value, FabError> {
        let pr = self
            .coordinator
            .open_pr(req_str(params, "trunk")?, actor, req_str(params, "title")?, req_str(params, "tip_ref")?)
            .map_err(map_coordinator_error)?;
        Ok(pr_json(&pr))
    }

    fn op_pr_reviews(&self, actor: &str, params: &Value) -> Result<Value, FabError> {
        let (trunk, pr_id) = (req_str(params, "trunk")?, req_u64(params, "pr_id")?);
        if let Some(verdict) = params.get("verdict").and_then(Value::as_str) {
            let pr = self.coordinator.add_pr_review(trunk, pr_id, actor, verdict).map_err(map_coordinator_error)?;
            return Ok(pr_json(&pr));
        }
        let reviews = self.coordinator.pr_reviews(trunk, pr_id).map_err(map_coordinator_error)?;
        Ok(json!({
            "trunk": trunk,
            "pr_id": pr_id,
            "reviews": reviews.iter().map(review_json).collect::<Vec<_>>(),
        }))
    }

    fn op_pr_merge(
        &self,
        actor: &str,
        params: &Value,
        expected_declaration_version: Option<u64>,
        expected_scope: Option<(String, String)>,
    ) -> Result<Value, FabError> {
        let trunk = req_str(params, "trunk")?.to_owned();
        let pr_id = req_u64(params, "pr_id")?;
        let expected_declaration_version = merge_declaration_version(params, expected_declaration_version)?;
        let key_id = req_str(params, "key_id")?.to_owned();
        let envelope_bytes = parse_envelope_bytes(params)?;
        let now = parse_now_timestamp(params)?;
        let attempt = params.get("attempt").and_then(Value::as_str).unwrap_or("pr-merge").to_owned();
        let outcome = self
            .coordinator
            .merge_pr(
                actor,
                PrMergeRequest {
                    trunk,
                    pr_id,
                    expected_declaration_version,
                    expected_scope,
                    key_id,
                    envelope_bytes,
                    now,
                    attempt,
                },
            )
            .map_err(map_coordinator_error)?;
        let mut val = outcome_json(&outcome);
        if let Some(obj) = val.as_object_mut() {
            obj.insert("pr_id".to_owned(), json!(pr_id));
            obj.insert("merged".to_owned(), json!(true));
        }
        Ok(val)
    }
}

fn outcome_json(outcome: &LandProposalOutcome) -> Value {
    let checks: Vec<Value> = outcome
        .admission
        .checks
        .iter()
        .map(|c| {
            json!({
                "check_id": c.check_id.as_str(),
                "positive_exit": c.positive_exit,
                "tooth_exit": c.tooth_exit,
            })
        })
        .collect();
    json!({
        "admitted": true,
        "repo_id": outcome.admission.repo_id.as_str(),
        "target_ref": outcome.target_ref,
        "old_oid": outcome.old_oid,
        "new_oid": outcome.new_oid,
        "base": outcome.admission.base.to_hex(),
        "tip": outcome.admission.tip.to_hex(),
        "tree": outcome.admission.tree.0.to_hex(),
        "candidate_tree": outcome.candidate_tree,
        "declaration_version": outcome.declaration_version,
        "transition": {
            "destination_ref": outcome.target_ref,
            "observed_base": outcome.old_oid,
            "candidate_tree": outcome.candidate_tree,
            "declaration_version": outcome.declaration_version,
        },
        "cone_sha256": hex_encode(&outcome.admission.cone_sha256),
        "receipt_sha256": hex_encode(&outcome.admission.receipt_sha256),
        "decision_digest": hex_encode(&outcome.admission.decision_digest),
        "checks": checks,
        "queue_state": outcome.queue_state.as_str(),
        "position": outcome.position,
        "generation": outcome.generation,
        "attempt": outcome.attempt,
        "reconciled_retry": outcome.reconciled_retry,
    })
}

fn merge_declaration_version(params: &Value, authorized: Option<u64>) -> Result<Option<u64>, FabError> {
    let caller = params.get("declaration_version").and_then(Value::as_u64);
    match (caller, authorized) {
        (Some(c), Some(a)) if a > 0 && c != a => Err(FabError::with_details(ErrorCode::Conflict, format!("declaration_version mismatch: caller {c}, trunk at {a}"), json!({ "expected_declaration_version": c, "actual_declaration_version": a }))),
        (Some(c), _) => Ok(Some(c)),
        (None, Some(a)) if a > 0 => Ok(Some(a)),
        _ => Ok(None),
    }
}

fn pr_json(pr: &PullRequestRecord) -> Value {
    json!({ "pr_id": pr.id, "trunk": pr.trunk, "author": pr.author, "title": pr.title, "base_ref": pr.base_ref, "tip_ref": pr.tip_ref, "merged": pr.merged, "decision_digest": pr.decision_digest, "reviews": pr.reviews.iter().map(review_json).collect::<Vec<_>>() })
}

fn review_json(r: &PrReview) -> Value { json!({ "reviewer": r.reviewer, "verdict": r.verdict }) }

fn opt_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, FabError> {
    opt_str(params, key).ok_or_else(|| FabError::bad_request(format!("missing required string field '{key}'")))
}

fn req_u64(params: &Value, key: &str) -> Result<u64, FabError> {
    params.get(key).and_then(Value::as_u64).ok_or_else(|| FabError::bad_request(format!("missing required integer field '{key}'")))
}

fn sql_err(ctx: &'static str) -> impl FnOnce(rusqlite::Error) -> FabError {
    move |e| FabError::internal(format!("sqlite {ctx} failed: {e}"))
}

fn lookup_project_id(conn: &Connection, project: &str) -> Result<String, FabError> {
    conn.query_row(
        "SELECT project_id FROM projects WHERE project_id = ?1 OR display_name = ?1 LIMIT 1",
        params![project],
        |r| r.get(0),
    )
    .optional()
    .map_err(sql_err("query"))?
    .ok_or_else(|| FabError::not_found(format!("unknown project '{project}'")))
}

fn agreement_conflict(agreement_id: &str, version: u64) -> FabError {
    FabError::new(
        ErrorCode::AgreementConflict,
        format!("{agreement_id} version {version} already says something else"),
    )
}

fn parse_check_specs(params: &Value, key: &str, missing_msg: &str) -> Result<Vec<GateCheckSpec>, FabError> {
    let items = params.get(key).and_then(Value::as_array).ok_or_else(|| FabError::bad_request(missing_msg))?;
    items.iter().map(parse_check_spec).collect()
}

fn parse_envelope_bytes(params: &Value) -> Result<Vec<u8>, FabError> {
    if let Some(hex) = params.get("envelope_hex").and_then(Value::as_str) { return hex_decode_lower(hex).ok_or_else(|| FabError::bad_request("envelope_hex must be lowercase hex")); }
    if let Some(text) = params.get("envelope_json").and_then(Value::as_str) { return Ok(text.as_bytes().to_vec()); }
    Err(FabError::bad_request("expected 'envelope_json' or 'envelope_hex' field"))
}

fn parse_now_timestamp(params: &Value) -> Result<UtcTimestamp, FabError> {
    if let Some(secs) = params.get("now_unix_secs").and_then(Value::as_i64) { return UtcTimestamp::from_unix_parts(secs, 0).ok_or_else(|| FabError::bad_request("invalid now_unix_secs")); }
    let dur = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    UtcTimestamp::from_unix_parts(dur.as_secs() as i64, dur.subsec_nanos()).ok_or_else(|| FabError::internal("system clock out of range"))
}

fn parse_command_spec(val: &Value) -> Result<CommandSpec, FabError> {
    let program = PathBuf::from(req_str(val, "program")?);
    let args: Vec<OsString> = val.get("args").and_then(Value::as_array).map(|arr| arr.iter().filter_map(Value::as_str).map(OsString::from).collect()).unwrap_or_default();
    let run_timeout = Duration::from_millis(val.get("run_timeout_ms").and_then(Value::as_u64).unwrap_or(10_000));
    let cleanup_grace = Duration::from_millis(val.get("cleanup_grace_ms").and_then(Value::as_u64).unwrap_or(2_000));
    Ok(CommandSpec { program, args, run_timeout, cleanup_grace })
}

fn parse_check_spec(val: &Value) -> Result<GateCheckSpec, FabError> {
    let id_str = req_str(val, "id")?;
    let id = CheckId::new(id_str).ok_or_else(|| FabError::bad_request(format!("invalid check id '{id_str}'")))?;
    let command = parse_command_spec(val);
    let input_patterns: Vec<String> = val.get("input_patterns").and_then(Value::as_array).ok_or_else(|| FabError::bad_request("check missing 'input_patterns' array"))?
        .iter().map(|v| v.as_str().map(str::to_owned).ok_or_else(|| FabError::bad_request("input_patterns entries must be strings"))).collect::<Result<Vec<_>, _>>()?;
    let kind = match req_str(val, "kind")? {
        "static_budget" => CheckKind::StaticBudget { max_budget: val.get("max_budget").and_then(Value::as_u64).ok_or_else(|| FabError::bad_request("static_budget check requires 'max_budget'"))? },
        "static_contract" => {
            let max_lines = val.get("max_lines").and_then(Value::as_u64).ok_or_else(|| FabError::bad_request("static_contract check requires 'max_lines'"))?;
            let cone = |key: &str| -> Result<ConePath, FabError> { let raw = req_str(val, key)?; ConePath::new(raw).ok_or_else(|| FabError::bad_request(format!("invalid {key} '{raw}'"))) };
            CheckKind::StaticContract(StaticContractSpec { max_lines, agents_path: cone("agents_path")?, claude_path: cone("claude_path")?, claude_target: req_str(val, "claude_target")?.to_owned() })
        }
        "behavioral" => {
            let command = parse_command_spec(val)?;
            let tooth = val.get("tooth").ok_or_else(|| FabError::bad_request("behavioral check requires 'tooth' object"))?;
            let path_str = req_str(tooth, "path")?;
            let tooth_path = ConePath::new(path_str).ok_or_else(|| FabError::bad_request(format!("invalid tooth path '{path_str}'")))?;
            let tooth_bytes = if let Some(h) = tooth.get("patch_hex").and_then(Value::as_str) { hex_decode_lower(h).ok_or_else(|| FabError::bad_request("tooth.patch_hex must be lowercase hex"))? }
                else if let Some(u) = tooth.get("patch_utf8").and_then(Value::as_str) { u.as_bytes().to_vec() }
                else { return Err(FabError::bad_request("tooth requires 'patch_utf8' or 'patch_hex'")); };
            let tooth_sha256 = sha256(&[&tooth_bytes]);
            let expected_exit_code = tooth.get("expected_exit").and_then(Value::as_i64).unwrap_or(1) as i32;
            let expected_failure_marker = req_str(tooth, "expected_failure_marker")?.to_owned();
            let forbidden_markers: Vec<String> = tooth.get("forbidden_markers").and_then(Value::as_array).map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
            CheckKind::Behavioral(ToothSpec { tooth_path, tooth_bytes, tooth_sha256, expected_exit_code, expected_failure_marker, forbidden_markers, tooth_command: command })
        }
        other => return Err(FabError::bad_request(format!("unknown check kind '{other}' (expected 'static_budget', 'behavioral' or 'static_contract')"))),
    };
    let command = match kind { CheckKind::StaticContract(_) => None, _ => Some(command?) };
    Ok(GateCheckSpec { id, kind, command, input_patterns })
}

fn map_coordinator_error(err: CoordinatorError) -> FabError {
    match err {
        CoordinatorError::InvalidArgument(msg) => FabError::bad_request(msg),
        CoordinatorError::UnknownTrunk(t) => FabError::not_found(format!("unknown trunk '{t}'")),
        CoordinatorError::UnapprovedCheck(msg) => FabError::forbidden(msg),
        CoordinatorError::UntrustedSigner(k) => FabError::forbidden(format!("untrusted receipt signer '{k}'")),
        CoordinatorError::SignerNotFound(k) => FabError::not_found(format!("signer '{k}' not found")),
        CoordinatorError::PrNotFound { trunk, pr_id } => FabError::not_found(format!("PR #{pr_id} not found on trunk '{trunk}'")),
        CoordinatorError::DeclarationVersionMismatch { expected, actual } => FabError::with_details(ErrorCode::Conflict, format!("trunk declaration_version changed: expected {expected}, actual {actual}"), json!({ "expected_declaration_version": expected, "actual_declaration_version": actual })),
        CoordinatorError::ScopeMismatch { expected, actual } => FabError::with_details(ErrorCode::Conflict, format!("trunk scope changed: expected {}/{}, actual {}/{}", expected.0, expected.1, actual.0, actual.1), json!({ "expected_scope": [expected.0, expected.1], "actual_scope": [actual.0, actual.1] })),
        CoordinatorError::StaleBase { expected, actual } => FabError::with_details(ErrorCode::Conflict, format!("stale base ref: expected {expected}, destination is {actual}"), json!({ "expected_base": expected, "actual_base": actual })),
        CoordinatorError::RefUpdateFailed(msg) => FabError::new(ErrorCode::Conflict, format!("destination ref update failed: {msg}")),
        CoordinatorError::ReceiptStoreFailed(msg) => FabError::internal(format!("land receipt persistence failed: {msg}")),
        CoordinatorError::QueueError(q) => FabError::with_details(ErrorCode::Conflict, format!("land queue rejected submission: {q:?}"), json!({ "queue_error": format!("{q:?}") })),
        CoordinatorError::GateRefused(refusal) => map_gate_refusal(&refusal),
        CoordinatorError::StatePoisoned => FabError::internal("land coordinator lock poisoned"),
    }
}

fn map_gate_refusal(refusal: &GateRefusal) -> FabError {
    let code = match refusal {
        GateRefusal::InvalidSignature | GateRefusal::KeyIdMismatch | GateRefusal::InvalidTrustedKey | GateRefusal::AlgorithmMismatch => ErrorCode::Unauthorized,
        _ => ErrorCode::BadRequest,
    };
    FabError::with_details(code, format!("gate refused: {refusal:?}"), json!({ "gate_refusal": format!("{refusal:?}") }))
}

/// Gen3 1c1df77a419d (`fabd/localrun.py` `finish_audits`): fold `audit-result.json` into
/// `qualification.json` atomically (`qualification.tmp`, fsync, replace). Returns `None` when
/// nothing to fold or on success; returns `"audit result unreadable, no receipt: <err>"` without
/// touching `qualification.json` on IO/JSON errors.
pub fn finish_audits(directory: &Path, evidence: Option<&Map<String, Value>>) -> Option<String> {
    let evidence = evidence.filter(|m| !m.is_empty())?;
    let result = directory.join("audit-result.json");
    if !result.exists() { return None; }
    let err = (|| -> Result<(), String> {
        let bytes = read_regular(&result).map_err(|e| e.to_string())?;
        let raw = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
        let receipt: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let mut merged = evidence.clone();
        merged.insert("audits".to_owned(), receipt);
        let body = fleetd_infra::pyjson::dumps_value(&Value::Object(merged), None, true);
        replace_atomic(&directory.join("qualification.json"), body.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| e.to_string())
    })()
    .err()?;
    Some(format!("audit result unreadable, no receipt: {err}"))
}

/// Fold `audit-result.json` using `qualification-request.json` and append `"fabd localrun: <reason>\n"`
/// to `log_path` when unreadable (gen3 1c1df77a419d `localrun.py` `main`).
pub fn finish_audits_into_log(directory: &Path, log_path: &Path) -> Option<String> {
    let req_path = directory.join("qualification-request.json");
    let bytes = match read_regular(&req_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("qualification request unreadable: {e}")),
    };
    let evidence = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v.as_object().cloned());
    let reason = finish_audits(directory, evidence.as_ref());
    if let Some(ref why) = reason {
        // fail-open-allow: append-only job log line when audit result is unreadable
        if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(log_path) {
            let _ = writeln!(fh, "fabd localrun: {why}");
        }
    }
    reason
}

/// Gen3 1c211a4d6ec6 (`fabd/holdclass.py` `RoomHoldStoreError`): raised when a room log exists
/// but cannot be opened, read, or decoded as UTF-8.
#[derive(Debug)]
pub struct RoomHoldStoreError { pub path: PathBuf, pub cause: String }

impl std::fmt::Display for RoomHoldStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "room hold log {} unreadable: {}", self.path.display(), self.cause)
    }
}
impl std::error::Error for RoomHoldStoreError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomHold { pub hold_class: String, pub blocking: bool, pub text: String }

/// Gen3 1c211a4d6ec6 (`fabd/holdclass.py` `read_room_holds`): `NotFound` alone returns empty;
/// any other open/read/UTF-8 error returns `Err(RoomHoldStoreError)` so callers fail closed.
pub fn read_room_holds(chat_dir: &Path, room: &str) -> Result<Vec<RoomHold>, RoomHoldStoreError> {
    let path = chat_dir.join(format!("{room}.jsonl"));
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(RoomHoldStoreError { path, cause: e.to_string() }),
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| RoomHoldStoreError { path: path.clone(), cause: e.to_string() })?;
    let mut holds = Vec::new();
    for line in text.lines() {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else { continue };
        let body = obj.get("text").and_then(Value::as_str).unwrap_or("");
        let upper = body.to_ascii_uppercase();
        if upper.contains("ADVICE: STOP") || upper.contains("ADVICE:STOP") {
            holds.push(RoomHold { hold_class: "STOP".to_owned(), blocking: true, text: body.to_owned() });
        }
    }
    Ok(holds)
}

/// True when any extracted room hold blocks agreement/land.
pub fn evaluate_room_holds(holds: &[RoomHold]) -> bool { holds.iter().any(|h| h.blocking) }

struct ParsedAgreementRecord {
    version_tag: u64,
    domain: String,
    agreement_id: String,
    version: u64,
    state: String,
    project: String,
    repo: String,
    tip: String,
    tree: String,
    seats: Vec<String>,
    authors: Vec<String>,
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn record_invalid(msg: impl Into<String>) -> FabError {
    FabError::new(ErrorCode::RecordInvalid, msg)
}

fn is_agreement_word(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
        })
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_branch_ref(r: &str) -> bool {
    if !r.starts_with("refs/heads/")
        || r.ends_with('/')
        || r.ends_with('.')
        || r.contains("..")
        || r.contains("@{")
        || r.contains("//")
    {
        return false;
    }
    if r.bytes().any(|b| {
        b <= 32
            || b == 127
            || matches!(b, b'\\' | b'~' | b'^' | b':' | b'?' | b'*' | b'[')
    }) {
        return false;
    }
    !r.split('/')
        .any(|seg| seg.starts_with('.') || seg.ends_with(".lock"))
}

fn req_hex_field<'a>(doc: &'a Map<String, Value>, field: &str, len: usize) -> Result<&'a str, FabError> {
    doc.get(field)
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex(s, len))
        .ok_or_else(|| {
            let kind = if len == 40 { "full lowercase 40-hex" } else { "lowercase SHA256" };
            record_invalid(format!("{field} must be {kind}"))
        })
}

fn parse_word_list(doc: &Map<String, Value>, field: &str) -> Result<Vec<String>, FabError> {
    let arr = doc
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| record_invalid(format!("{field} must be a list of names")))?;
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = BTreeSet::new();
    for item in arr {
        let s = item
            .as_str()
            .filter(|v| is_agreement_word(v))
            .ok_or_else(|| record_invalid(format!("{field} must be a list of names")))?;
        if !seen.insert(s) {
            return Err(record_invalid(format!("{field} names one seat twice")));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

fn parse_agreement_record(text: &str) -> Result<ParsedAgreementRecord, FabError> {
    let val = decode_strict(text.as_bytes())
        .map_err(|e| record_invalid(format!("the record is not valid JSON: {e}")))?;
    let doc = val
        .as_object()
        .ok_or_else(|| record_invalid("the record is not an object"))?;
    let version_tag = doc
        .get("v")
        .and_then(Value::as_u64)
        .filter(|&v| v == 1 || v == 2)
        .ok_or_else(|| record_invalid("record version must be 1 or 2"))?;
    let mut expected: Vec<&str> = AGREEMENT_BASE_FIELDS.to_vec();
    if version_tag == 2 {
        expected.extend_from_slice(&AGREEMENT_PATCH_FIELDS);
    }
    let expected_set: BTreeSet<&str> = expected.iter().copied().collect();
    if let Some(extra) = doc.keys().map(String::as_str).find(|k| !expected_set.contains(k)) {
        return Err(record_invalid(format!("unknown field {extra}")));
    }
    for field in &expected {
        if !doc.contains_key(*field) {
            return Err(record_invalid(format!("the record lacks {field}")));
        }
    }
    let word = |field: &str| -> Result<String, FabError> {
        doc.get(field)
            .and_then(Value::as_str)
            .filter(|s| is_agreement_word(s))
            .map(str::to_owned)
            .ok_or_else(|| record_invalid(format!("{field} is not a name")))
    };
    let domain = word("domain")?;
    let agreement_id = word("agreement_id")?;
    let project = word("project")?;
    let repo = word("repo")?;
    let _room = word("room")?;
    let version = doc
        .get("version")
        .and_then(Value::as_u64)
        .filter(|&n| n >= 1)
        .ok_or_else(|| record_invalid("version must be a whole number from 1"))?;
    let state = doc
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "AGREED" | "RETRACTED"))
        .map(str::to_owned)
        .ok_or_else(|| record_invalid("state is not AGREED or RETRACTED"))?;
    let tip = req_hex_field(doc, "tip", 40)?.to_owned();
    let tree = req_hex_field(doc, "tree", 40)?.to_owned();
    let seats = parse_word_list(doc, "seats")?;
    let authors = parse_word_list(doc, "authors")?;
    if version_tag == 2 {
        validate_agreement_v2_patch(doc, &domain, &project, &repo, &tip, &tree)?;
    }
    Ok(ParsedAgreementRecord {
        version_tag,
        domain,
        agreement_id,
        version,
        state,
        project,
        repo,
        tip,
        tree,
        seats,
        authors,
    })
}

fn validate_agreement_v2_patch(
    doc: &Map<String, Value>,
    domain: &str,
    project: &str,
    repo: &str,
    tip: &str,
    tree: &str,
) -> Result<(), FabError> {
    if doc.get("binding").and_then(Value::as_str) != Some("lane-patch")
        || doc.get("delta_algorithm").and_then(Value::as_str) != Some(AGREEMENT_DELTA_ALGORITHM)
    {
        return Err(record_invalid(
            "v2 requires lane-patch and the canonical delta algorithm",
        ));
    }
    let base = req_hex_field(doc, "base", 40)?;
    let base_tree = req_hex_field(doc, "base_tree", 40)?;
    let _patch_id = req_hex_field(doc, "patch_id", 40)?;
    let _delta_sha256 = req_hex_field(doc, "delta_sha256", 64)?;
    let scope_digest = req_hex_field(doc, "scope_digest", 64)?;
    let target_ref = doc
        .get("target_ref")
        .and_then(Value::as_str)
        .filter(|s| is_valid_branch_ref(s))
        .ok_or_else(|| record_invalid("target_ref must be a valid full branch ref"))?;
    let expected_scope_bytes = canonical_json_bytes(&json!({
        "binding": "lane-patch",
        "domain": domain,
        "project": project,
        "repo": repo,
        "target_ref": target_ref,
    }))?;
    if scope_digest != sha256_hex(&expected_scope_bytes) {
        return Err(record_invalid(
            "scope_digest differs from static signature scope",
        ));
    }
    let files = doc
        .get("files")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let Some(files) = files else {
        return Err(record_invalid("an empty patch cannot authorize a LAND"));
    };
    if base == tip || base_tree == tree {
        return Err(record_invalid("an empty patch cannot authorize a LAND"));
    }
    let mut previous: Option<Vec<u8>> = None;
    for entry in files {
        let Some(fobj) = entry.as_object().filter(|m| m.len() == 5) else {
            return Err(record_invalid(
                "file entries must contain exactly path_b64, old/new mode and old/new oid",
            ));
        };
        let Some(path_b64) = fobj.get("path_b64").and_then(Value::as_str) else {
            return Err(record_invalid("path_b64 is not standard base64"));
        };
        let Some(path) = base64_decode(path_b64) else {
            return Err(record_invalid("path_b64 is not standard base64"));
        };
        if base64_encode(&path) != path_b64
            || path.is_empty()
            || path[0] == b'/'
            || path.contains(&0)
            || path
                .split(|&b| b == b'/')
                .any(|p| p.is_empty() || p == b"." || p == b".." || p.eq_ignore_ascii_case(b".git"))
        {
            return Err(record_invalid("file path must be a nonempty safe raw Git path"));
        }
        if previous.as_deref().is_some_and(|prev| prev >= path.as_slice()) {
            return Err(record_invalid(
                "file paths must be unique and sorted by decoded bytes",
            ));
        }
        previous = Some(path);
        let side = |mode_k: &str, oid_k: &str| -> Result<(&str, &str), FabError> {
            let mode = fobj.get(mode_k).and_then(Value::as_str).unwrap_or("");
            let oid = fobj.get(oid_k).and_then(Value::as_str).unwrap_or("");
            if !matches!(mode, "000000" | "100644" | "100755" | "120000" | "160000")
                || !is_lower_hex(oid, 40)
            {
                return Err(record_invalid("file modes and full object ids are malformed"));
            }
            let zero_oid = oid.bytes().all(|b| b == b'0');
            if (mode == "000000") != zero_oid {
                return Err(record_invalid(
                    "absent file must have zero mode and zero object id",
                ));
            }
            Ok((mode, oid))
        };
        let (old_mode, old_oid) = side("old_mode", "old_oid")?;
        let (new_mode, new_oid) = side("new_mode", "new_oid")?;
        if (old_mode, old_oid) == (new_mode, new_oid) {
            return Err(record_invalid("file entry changes nothing"));
        }
    }
    Ok(())
}

fn ssh_str_push(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

fn read_ssh_str<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let end_len = pos.checked_add(4)?;
    let len = u32::from_be_bytes(buf.get(*pos..end_len)?.try_into().ok()?) as usize;
    let end = end_len.checked_add(len)?;
    let slice = buf.get(end_len..end)?;
    *pos = end;
    Some(slice)
}

fn decode_openssh_ed25519(raw: &str) -> Result<(String, [u8; 32]), FabError> {
    let invalid = || FabError::new(ErrorCode::Invalid, "public_key must be one ssh-ed25519 key");
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.contains(['\0', '\n', '\r']) {
        return Err(invalid());
    }
    let mut parts = trimmed.split_ascii_whitespace();
    let (Some("ssh-ed25519"), Some(blob_b64)) = (parts.next(), parts.next()) else {
        return Err(invalid());
    };
    let decoded = base64_decode(blob_b64).ok_or_else(invalid)?;
    if base64_encode(&decoded) != blob_b64 {
        return Err(invalid());
    }
    let mut pos = 0usize;
    let (Some(kind), Some(pk_slice)) = (
        read_ssh_str(&decoded, &mut pos),
        read_ssh_str(&decoded, &mut pos),
    ) else {
        return Err(invalid());
    };
    if pos != decoded.len() || kind != b"ssh-ed25519" {
        return Err(invalid());
    }
    let pk: [u8; 32] = pk_slice.try_into().map_err(|_| invalid())?;
    Ok((format!("ssh-ed25519 {blob_b64}"), pk))
}

fn clean_ssh_public_key(raw: &str) -> Result<String, FabError> {
    decode_openssh_ed25519(raw).map(|(clean, _)| clean)
}

fn parse_openssh_ed25519_pk(public_key: &str) -> Option<[u8; 32]> {
    decode_openssh_ed25519(public_key).ok().map(|(_, pk)| pk)
}

fn verify_sshsig_ed25519(pk: &[u8; 32], namespace: &str, msg: &[u8], pem: &str) -> bool {
    let lines: Vec<&str> = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 3
        || lines[0] != "-----BEGIN SSH SIGNATURE-----"
        || lines[lines.len() - 1] != "-----END SSH SIGNATURE-----"
    {
        return false;
    }
    let Some(blob) = base64_decode(&lines[1..lines.len() - 1].concat()) else {
        return false;
    };
    if blob.get(..10) != Some(b"SSHSIG\x00\x00\x00\x01".as_slice()) {
        return false;
    }
    let mut pos = 10usize;
    let (Some(pkb), Some(ns), Some(res), Some(alg), Some(sb)) = (
        read_ssh_str(&blob, &mut pos),
        read_ssh_str(&blob, &mut pos),
        read_ssh_str(&blob, &mut pos),
        read_ssh_str(&blob, &mut pos),
        read_ssh_str(&blob, &mut pos),
    ) else {
        return false;
    };
    let mut expected_pkb = Vec::with_capacity(51);
    ssh_str_push(&mut expected_pkb, b"ssh-ed25519");
    ssh_str_push(&mut expected_pkb, pk);
    if pos != blob.len()
        || pkb != expected_pkb.as_slice()
        || ns != namespace.as_bytes()
        || !res.is_empty()
    {
        return false;
    }
    let hash_bytes: Vec<u8> = match alg {
        b"sha512" => sha512(&[msg]).to_vec(),
        b"sha256" => sha256(&[msg]).to_vec(),
        _ => return false,
    };
    let mut sp = 0usize;
    let (Some(kind), Some(raw_sig)) = (read_ssh_str(sb, &mut sp), read_ssh_str(sb, &mut sp)) else {
        return false;
    };
    if sp != sb.len() || kind != b"ssh-ed25519" {
        return false;
    }
    let Ok(sig): Result<[u8; 64], _> = raw_sig.try_into() else {
        return false;
    };
    let mut signing_data = Vec::with_capacity(88 + namespace.len());
    signing_data.extend_from_slice(b"SSHSIG");
    for part in [namespace.as_bytes(), b"" as &[u8], alg, hash_bytes.as_slice()] {
        ssh_str_push(&mut signing_data, part);
    }
    ed25519_verify(pk, &signing_data, &sig)
}

fn verify_agreement_signature(
    text: &str,
    signature: &str,
    signers: &[(String, String)],
    namespace: &str,
) -> Result<String, FabError> {
    if signers.is_empty() {
        return Err(FabError::new(
            ErrorCode::AgreementUnverifiable,
            "this project trusts no signer; admin.agreement.signer.add",
        ));
    }
    for (name, public_key) in signers {
        if parse_openssh_ed25519_pk(public_key)
            .is_some_and(|pk| verify_sshsig_ed25519(&pk, namespace, text.as_bytes(), signature))
        {
            return Ok(name.clone());
        }
    }
    Err(FabError::new(
        ErrorCode::BadSignature,
        "no signer this project trusts made this signature over this record",
    ))
}
