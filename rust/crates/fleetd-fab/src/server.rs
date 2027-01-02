//! Complete RPC dispatcher with idempotency receipts,
//! tamper-evident `audit_outbox` recording, `_credential_stands` checks, and read-only
//! `status.read`/`capacity.read` guarantees.

use crate::engine::{node_stalled_text, JobEngine, SubmitRequest};
use crate::policy::{canonical_payload_hash, extract_idempotency_key, PolicyEngine};
use crate::witness;
use crate::sources::SourceStore;
use crate::storage::StorageManager;
use crate::store::{
    classify_failure, FabStore, FailureClass, ForgeKeyRecord, Grant, JobRecord, JobState, NodeHold,
    NodeRecord, NodeStatus, Principal, PrincipalKey, PrincipalToken, Project, ReceiptMatch, Repo,
    FAILURE_CLASS_KEY,
};
use crate::{base64_encode, now_ms, FabConfig, FabError};
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256_hex};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

/// The one plain sentence an installed older client hears when it still asks fabd for `fab land --tip` or any of its RPCs.
pub const GONE_LAND_MESSAGE: &str = "gone: use fleet land enter";

/// A UTC second as `YYYY-MM-DDTHH:MM:SSZ`, or `UNKNOWN` when the clock cannot place it.
pub(crate) fn utc_second(ms: u64) -> String {
    i64::try_from(ms / 1000).ok()
        .and_then(|s| fleetd_infra::time::UtcTimestamp::from_unix_parts(s, (ms % 1000) as u32 * 1_000_000))
        .map_or_else(|| "UNKNOWN".to_owned(), |t| t.format_utc_seconds())
}

const GONE_LAND_OPS: &[&str] = &[
    "agreement.publish",
    "admin.agreement.catalog.approve",
    "admin.agreement.signer.add",
    "admin.agreement.signer.revoke",
    "land.log",
    "land.propose",
    "land.status",
    "land.resume",
    "trunk.declare",
    "pr.open",
    "pr.reviews",
    "pr.merge",
    "modules.list",
    "select.inspect",
    "patch.preview",
];

pub struct RpcContext<'a> {
    pub config: &'a FabConfig,
    pub store: &'a Arc<Mutex<Box<dyn FabStore>>>,
    pub policy: &'a Arc<PolicyEngine>,
    pub engine: &'a Arc<JobEngine>,
    pub sources: &'a Arc<SourceStore>,
    pub storage: &'a Arc<StorageManager>,
    pub(crate) conn_accounting: &'a Arc<Mutex<crate::ConnAccounting>>,
    /// Held from a keyed write's receipt check to its receipt record, so one idempotency key admits one execution
    /// however many callers race it. Coarse (every keyed write), and unkeyed calls never take it.
    pub writes_under_way: &'a WritesUnderWay,
    pub admission_closed: &'a Arc<AtomicBool>,
    pub(crate) inventory_error: &'a Mutex<Option<(String, String)>>,
    pub admission_reason: &'a Arc<Mutex<Option<String>>>,
    pub gateway: Option<&'a Arc<crate::door_bridge::GatewayDaemon>>,
    /// The node power owner (`fab sleep`, `fab down`, `fab up`, `fab wake`); None when no executor names a power binding.
    pub node_power: Option<&'a Arc<crate::node_power::NodePower>>,
    /// The owner of planned box restarts (`fab maint reboot`); None on a worker.
    pub node_reboot: Option<&'a Arc<crate::node_reboot::NodeReboot>>,
    /// Durable `<state_root>/node-gc.json` book and periodic GC duty.
    pub node_gc: &'a Arc<crate::node_gc::NodeGcBook>,
    /// Remote node runner (used by live `node.gc` when remote SSH is configured).
    pub node_runner: &'a Arc<crate::node_runner::NodeRunner>,
}

impl RpcContext<'_> {
    fn lock_store(&self) -> Result<std::sync::MutexGuard<'_, Box<dyn FabStore>>, FabError> {
        let asked = std::time::Instant::now();
        let guard = self.store.lock().map_err(|_| FabError::internal("store lock poisoned"));
        self.engine.note_lock_wait(asked.elapsed());
        guard
    }

    fn sync_gateway_keys(&self, snap: &crate::store::StoreSnapshot) -> Result<(), FabError> {
        let Some(gw) = self.gateway else { return Ok(()); };
        let rows: Vec<(String, String)> = snap
            .principals
            .values()
            .filter(|p| p.active)
            .flat_map(|p| {
                p.keys
                    .iter()
                    .filter(|k| !k.revoked)
                    .map(|k| (k.key_id.clone(), k.public_key_hex.clone()))
            })
            .collect();
        gw.write_keys(&rows)
    }
}

/// The keyed writes under way, by receipt key: a second call of one waits for the first and then reads its receipt.
/// Two writes of different keys never wait for each other here.
#[derive(Default)]
pub struct WritesUnderWay { keys: Mutex<BTreeSet<String>>, left: Condvar }

pub(crate) struct WriteUnderWay<'a> { all: &'a WritesUnderWay, key: String }

impl WritesUnderWay {
    pub(crate) fn enter(&self, key: String) -> WriteUnderWay<'_> {
        let keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let mut keys = self.left.wait_while(keys, |held| held.contains(&key)).unwrap_or_else(PoisonError::into_inner);
        keys.insert(key.clone());
        WriteUnderWay { all: self, key }
    }
}

impl Drop for WriteUnderWay<'_> {
    fn drop(&mut self) {
        self.all.keys.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
        self.all.left.notify_all();
    }
}

pub struct RpcDispatcher;

/// The policy keys a reader takes live that the fab catalog does not hold, but for those a policy group answers for
/// (RpcDispatcher::reads_live). A key of the catalog says it there, in `fabd_reads`.
const READ_LIVE: &[&str] = &[
    "placement.pack_first", "placement.preferred_pin_respects_calm", "placement.admit_io_pressure_max_pct",
    crate::engine::PIN_HOLD_OVERCOMMIT, "placement.gate_preempt_max", "placement.io_settle_s", "placement.leased_slot_net_of_existing", "placement.preempt_max_age_s",
    "placement.memory_claims_used", "placement.memory_claims", "placement.scratch_family_prior", "placement.memory_family_prior",
    crate::engine::MEMORY_ASK_STANDS, crate::engine::SCRATCH_ASK_STANDS, crate::engine::SCRATCH_UNSEEN_FLOOR, crate::engine::SLOT_IDLE_PROBE,
    crate::compiler_use::MEMORY_OWN_RUNS, crate::compiler_use::MEMORY_OWN_HEADROOM, "placement.learned_memory", "placement.disk_claims", "placement.learned_scratch", "placement.disk_claims_written",
    "job.disk_full_requeue", crate::engine::LEARNED_CLAIMS, crate::engine::MEASURED_CLAIM,
    crate::engine::CLAIM_SETTLE, crate::engine::CLAIM_GROWTH, crate::engine::CREDITS_WRITTEN, crate::engine::REQUIRE_REPO_TOOLCHAIN, crate::engine::FLOOR_READS_MEASURED,
    crate::engine::REQUIRE_TEST_NEEDS,
    crate::engine::DISK_OVERFLOW, crate::engine::DISK_OVERFLOW_KEEP_GB, crate::engine::SPILL_WARM_WAIT_S, crate::engine::WARM_KIND_EXTRA_MAX_S,
    "fab.shares", "fab.share_alarm_min",
    "artifact.error_exit", "ci.shell_compiler_use", "ci.compiler_use_default",
    crate::engine::RUSTC_RAM_TEMPS, "job.checkout_mount", "job.sccache_mount",
    "job.sandbox", "job.sandbox_network", "job.sandbox_hide", "job.sandbox_home_keep", "job.silence_s", "job.silence_busy_cpu_s", "job.silence_declared_max_s", "job.service_idle_held_s", "job.silent_snapshot_bytes",
    "node.pin_patience_s", "node.pinned_drain_enabled", "node.pinned_drain_max_hold_s", crate::engine::idle_claims::PIN_BACKFILL_S, "node.link_jobs", "node.link_slot_wait_max_s", "node.link_slot_poll_ms",
    "placement.admit_by_measured", "placement.finish_runs_min", "placement.finish_wait_max_s", "placement.gate_min_cores", "placement.rank_by_finish_all", "placement.rank_tie_margin",
    "placement.learned_claim_runs", crate::engine::LEARN_BY_TESTS, crate::engine::LEARNED_CLAIM_PRIOR_RUNS,
    "placement.leased_slot_fresh_s", "placement.meter_queue_max_s", crate::resource_meter::METER_FILE,
    crate::compiler_use::BASH_COLD_KINDS, crate::compiler_use::BASH_COLD_SCOPE, crate::pass_overs::ROWS_MAX, crate::pass_overs::KEEP_S, crate::pass_overs::GAP_S, crate::pass_overs::NOTE_S,
    "node.reboot_check_s", "node.reboot_retry_s", "node.reboot_command", "node.reboot_modules",
    "read.history_rows", "read.status_limit", "read.waits_window_s", "read.waits_window_max_s",
];

impl RpcDispatcher {
    pub(crate) fn is_gc_preview(op: &str, params: &Value) -> bool {
        op == "node.gc"
            && params
                .get("dry")
                .or_else(|| params.get("dry_run"))
                .and_then(Value::as_bool)
                == Some(true)
    }

    pub fn is_mutating_op(op: &str) -> bool {
        !matches!(
            op,
            "ping"
                | "whoami"
                | "config.get"
                | "records.list"
                | "source.check"
                | "input.have"
                | "input.check"
                | "input.drop.preview"
                | "job.get"
                | "job.wait"
                | "job.list"
                | "job.log"
                | "job.top"
                | "job.artifacts"
                | "job.preview"
                | "hub.port.preview"
                | "status.read"
                | "capacity.read"
                | "node.list"
                | "node.holds"
                | "admin.stats"
                | "witness.heads"
                | "land.log"
                | "land.status"
                | "modules.list"
                | "select.inspect"
                | "patch.preview"
        )
    }

    pub fn dispatch_with_raw(
        ctx: &RpcContext<'_>,
        actor: &str,
        op: &str,
        params: Value,
        raw_bytes: Option<Vec<u8>>,
    ) -> Result<(Value, Option<Vec<u8>>), FabError> {
        let keyed = Self::is_mutating_op(op)
            && !Self::is_gc_preview(op, &params)
            && extract_idempotency_key(op, &params).is_some();
        let _alone = extract_idempotency_key(op, &params).filter(|_| keyed)
            .map(|key| ctx.writes_under_way.enter(crate::store::receipt_key(actor, op, key)));
        let result = Self::dispatch_once(ctx, actor, op, params, raw_bytes)?;
        if op == "job.artifacts" {
            return Self::attach_job_artifacts_tar(ctx, actor, result);
        }
        Ok((result, None))
    }

    pub(crate) fn canonical_project<'a>(snap: &'a crate::store::StoreSnapshot, name: &'a str) -> &'a str {
        Self::find_project(snap, name).ok().flatten().unwrap_or(name)
    }

    /// The id of the project `name` means, None when it means none; Err holds the ids when it means more than one.
    pub(crate) fn find_project<'a>(snap: &'a crate::store::StoreSnapshot, name: &str) -> Result<Option<&'a str>, Vec<&'a str>> {
        if let Some((id, _)) = snap.projects.get_key_value(name) { return Ok(Some(id)); }
        let ids = |is: &dyn Fn(&Project) -> bool| -> Vec<&'a str> { snap.projects.iter().filter(|(_, p)| is(p)).map(|(id, _)| id.as_str()).collect() };
        let mut hits = ids(&|p| p.extra.get("display_name").and_then(Value::as_str) == Some(name));
        if hits.is_empty() { hits = ids(&|p| Self::former_names(p).any(|n| n == name)); }
        if hits.len() > 1 { Err(hits) } else { Ok(hits.pop()) }
    }

    fn former_names(p: &Project) -> impl Iterator<Item = &str> {
        p.extra.get(FORMER_KEY).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
    }

    fn op_project_rename(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let (id, name) = (req_str(params, "project")?.to_owned(), req_str(params, "name")?.to_owned());
        let mut guard = ctx.lock_store()?;
        if ctx.policy.ensure_domain_admin(guard.as_ref(), actor).is_err() {
            ctx.policy.authorize(guard.as_ref(), actor, "project.onboard", None, None)?;
        }
        if name.is_empty() || name.len() > 128 || name.starts_with("deleted.") || name.contains(|c: char| c == '/' || c.is_whitespace() || c.is_control()) {
            return Err(FabError::bad_request(format!("'{name}' is no project name")));
        }
        let snap = guard.snapshot();
        let Some(project) = snap.projects.get(&id) else { return Err(FabError::bad_request(format!("no project '{id}' to rename"))) };
        let was = project.extra.get("display_name").and_then(Value::as_str).unwrap_or(&id).to_owned();
        if let Some(other) = snap.projects.iter().find(|(other, p)| **other != id
            && (**other == name || p.extra.get("display_name").and_then(Value::as_str) == Some(&name) || Self::former_names(p).any(|n| n == name))) {
            return Err(FabError::forbidden(format!("the name '{name}' is the project {}'s; nothing changed", other.0)));
        }
        Self::not_removed(snap, &name)?;
        if was == name {
            return Ok(json!({ "project": id, "name": name, "renamed": false }));
        }
        let mut former: Vec<String> = Self::former_names(project).filter(|n| *n != name && *n != was).map(str::to_owned).collect();
        former.push(was.clone());
        if let Some(project) = guard.snapshot_mut().projects.get_mut(&id) {
            project.extra.insert("display_name".to_owned(), json!(name));
            project.extra.insert(FORMER_KEY.to_owned(), json!(former));
        }
        guard.commit()?;
        Ok(json!({ "project": id, "name": name, "was": was, "renamed": true }))
    }

    fn canonical_scope(ctx: &RpcContext<'_>, params: Value) -> Result<Value, FabError> {
        if params.get("project").and_then(Value::as_str).is_none() { return Ok(params); }
        Ok(Self::canonical_scope_in(ctx.lock_store()?.snapshot(), params))
    }

    /// `params` with its project and repo named by id.
    pub(crate) fn canonical_scope_in(snap: &crate::store::StoreSnapshot, mut params: Value) -> Value {
        let Some(name) = params.get("project").and_then(Value::as_str) else { return params };
        let display = |extra: &BTreeMap<String, Value>| extra.get("display_name").and_then(Value::as_str).map(str::to_owned);
        let project = Self::canonical_project(snap, name).to_owned();
        if let Some(repo) = params.get("repo").and_then(Value::as_str).map(str::to_owned) {
            if !snap.repos.contains_key(&format!("{project}/{repo}")) {
                let hits: Vec<&String> = snap.repos.values()
                    .filter(|r| r.project == project && display(&r.extra).as_deref() == Some(repo.as_str()))
                    .map(|r| &r.name).collect();
                if let [one] = hits.as_slice() { params["repo"] = json!(one); }
            }
        }
        params["project"] = json!(project);
        params
    }

    fn dispatch_once(
        ctx: &RpcContext<'_>,
        actor: &str,
        op: &str,
        params: Value,
        raw_bytes: Option<Vec<u8>>,
    ) -> Result<Value, FabError> {
        let params = Self::canonical_scope(ctx, params)?;
        let preview = Self::is_gc_preview(op, &params);
        let mutating = Self::is_mutating_op(op) && !preview;
        if op == "job.submit" {
            Self::validate_submit_custody(&params)?;
        }
        let payload_hash = if matches!(op, "job.cancel" | "job.resize") {
            let mut target = params.clone();
            if let Some(obj) = target.as_object_mut() {
                obj.remove("by");
                obj.remove("reason");
            }
            canonical_payload_hash(op, &target)?
        } else {
            canonical_payload_hash(op, &params)?
        };

        // 1. Validate credential stands and check idempotency receipt before executing.
        // A live dry preview is a fresh read, never an ordinary GC receipt lookup or write.
        let idempotency_key = if preview {
            None
        } else {
            extract_idempotency_key(op, &params).map(str::to_owned)
        };

        if let Some(key) = &idempotency_key {
            ctx.policy.validate_idempotency_key(key)?;
        }

        if op != "ping" {
            let guard = ctx.lock_store()?;
            ctx.policy.ensure_credential_stands(guard.as_ref(), actor)?;
            if GONE_LAND_OPS.contains(&op) {
                return Err(FabError::bad_request(GONE_LAND_MESSAGE));
            }
            if matches!(op, "job.cancel" | "job.resize") {
                Self::validate_cancel(ctx, &params)?;
            }
            if let Some(key) = &idempotency_key {
                match Self::authorized_receipt(
                    guard.as_ref(),
                    ctx.policy,
                    actor,
                    op,
                    &params,
                    key,
                    &payload_hash,
                )? {
                    ReceiptMatch::New => {}
                    ReceiptMatch::Replay(cached) => return Self::replayed_answer(guard.as_ref(), op, &params, cached),
                    ReceiptMatch::Conflict {
                        expected_hash,
                        actual_hash,
                        of,
                    } => {
                        let names = match of.filter(|_| op == "job.submit") {
                            Some(job) => format!(": it names job {job}, which was given another commit, patch, command or option; nothing ran now. Take another key, or none"),
                            None => String::new(),
                        };
                        return Err(FabError::with_details(
                            crate::ErrorCode::PayloadConflict,
                            format!(
                                "idempotency_key '{key}' reused with different canonical payload{names}"
                            ),
                            json!({
                                "expected_payload_hash": expected_hash,
                                "actual_payload_hash": actual_hash,
                            }),
                        ));
                    }
                }
            }
        }

        // 2. Dispatch op.
        let result = match op {
            // --- Core / Identity / Config ---
            "ping" => Ok(json!({
                "pong": true,
                "domain_id": ctx.config.domain_id,
                "proto": ctx.config.proto_version,
                "ts_ms": now_ms(),
            })),
            "whoami" => Self::op_whoami(ctx, actor),
            "config.get" => Self::op_config_get(ctx, actor, &params),
            "config.set" | "admin.config.set" => Self::op_config_set(ctx, actor, &params),
            "project.onboard" => Self::op_project_onboard(ctx, actor, &params),
            "project.rename" | "admin.project.rename" => Self::op_project_rename(ctx, actor, &params),
            "records.list" => Self::op_records_list(ctx, actor, &params),

            // --- Sources & Inputs ---
            "source.check" => Self::op_source_check(ctx, actor, &params),
            "source.put" => Self::op_source_put(ctx, actor, &params, raw_bytes),
            "input.have" => Self::op_input_have(ctx, actor, &params),
            "input.check" => Self::op_input_check(ctx, actor, &params),
            "input.put" => Self::op_input_put(ctx, actor, &params, raw_bytes),
            "input.blobs" => Self::op_input_blobs(ctx, actor, &params, raw_bytes),
            "input.manifest" => Self::op_input_manifest(ctx, actor, &params, raw_bytes),
            "input.drop" => Self::op_input_drop(ctx, actor, &params),
            "input.drop.preview" => Self::op_input_drop_preview(ctx, actor, &params),

            // --- Jobs & Execution ---
            "job.submit" => Self::op_job_submit(ctx, actor, &params, idempotency_key.clone().map(|key| (key, payload_hash.clone()))),
            "job.get" => Self::op_job_get(ctx, actor, &params),
            "job.wait" => Self::op_job_wait(ctx, actor, &params),
            "job.list" => Self::op_job_list(ctx, actor, &params),
            "job.log" => Self::op_job_log(ctx, actor, &params),
            "job.cancel" => Self::op_job_cancel(ctx, actor, &params),
            "job.resize" => Self::op_job_resize(ctx, actor, &params),
            "job.priority" => Self::op_job_priority(ctx, actor, &params),
            "job.top" => Self::op_job_top(ctx, actor, &params),
            "job.reconcile" => Self::op_job_reconcile(ctx, actor, &params),
            "job.artifacts" => Self::op_job_artifacts(ctx, actor, &params),
            "job.artifacts_received" => Self::op_job_artifacts_received(ctx, actor, &params),
            "job.preview" | "hub.port.preview" => Self::op_job_preview(ctx, actor, &params),

            // --- Status & Capacity (strictly read-only, never mutates down-cache) ---
            "status.read" => Self::op_status_read(ctx, actor, &params),
            "capacity.read" => Self::op_capacity_read(ctx, actor, &params),
            "placement.health" => Self::op_placement_health(ctx, actor, &params),

            // --- Nodes / Power / Book / Maint / Disk ---
            "node.list" => Self::op_node_list(ctx),
            "node.holds" => Self::op_node_holds(ctx, &params),
            "node.register" => Self::op_node_register(ctx, actor, &params),
            "node.remove" => Self::op_node_remove(ctx, actor, &params),
            "node.join" => {
                // How a lent machine stands is anyone's to read; whose source may go to a machine is an admin's to say.
                if params.get("action").and_then(Value::as_str) != Some("status") {
                    Self::domain_admin(ctx, actor).map_err(|mut e| {
                        e.message.push_str("\nA look takes the same right as adding. On a Fab you set up with fab init-local, run fab node add from that project's folder; elsewhere ask the one named above to run it.");
                        e
                    })?;
                }
                crate::lent::op_join(ctx.config, ctx.store, actor, &params, |fields| Self::op_node_register(ctx, actor, &fields).map(|_| ()))
            }
            "node.book" => Self::op_node_book(ctx, actor, &params),
            "node.pin" => Self::op_node_pin(ctx, actor, &params),
            "node.gc" => Self::op_node_gc(ctx, actor, &params),
            "node.wake" => Self::op_node_wake(ctx, actor, &params),
            "node.sleep" => Self::op_node_power(ctx, actor, &params, "sleep"),
            "node.down" => Self::op_node_power(ctx, actor, &params, "down"),
            "node.up" => Self::op_node_power(ctx, actor, &params, "up"),
            "node.want" => Self::op_node_want(ctx, actor, &params),
            "node.maintenance" => Self::op_node_maintenance(ctx, actor, &params),
            "node.reboot" => Self::op_node_reboot(ctx, actor, &params),
            "node.drain" => Self::op_node_drain(ctx, actor, &params),

            // --- Grants & Domain Admin ---
            "admin.domain.admin.add" => Self::op_domain_admin_set(ctx, actor, &params, true),
            "admin.domain.admin.remove" => Self::op_domain_admin_set(ctx, actor, &params, false),
            "admin.principal.add" => Self::op_principal_add(ctx, actor, &params),
            "admin.principal.delete" => Self::op_principal_delete(ctx, actor, &params),
            "admin.key.add" => Self::op_key_add(ctx, actor, &params),
            "admin.token.add" => Self::op_token_add(ctx, actor, &params),
            "admin.credential.revoke" => Self::op_credential_revoke(ctx, actor, &params),
            "admin.project.add" => Self::op_project_add(ctx, actor, &params),
            "admin.project.delete" => Self::op_project_delete(ctx, actor, &params),
            "admin.project.onboard" => Self::op_member_onboard(ctx, actor, &params),
            "admin.project.take_back" => Self::op_member_take_back(ctx, actor, &params),
            "admin.repo.add" => Self::op_repo_add(ctx, actor, &params),
            "admin.grant.add" => Self::op_grant_add(ctx, actor, &params),
            "admin.grant.revoke" => Self::op_grant_revoke(ctx, actor, &params),
            "admin.node.hold" => Self::op_node_hold(ctx, actor, &params),
            "admin.admission" => Self::op_admin_admission(ctx, actor, &params),
            "admin.dispatch" => Self::op_admin_dispatch(ctx, actor, &params),
            "admin.gateway" => Self::op_admin_gateway(ctx, actor, &params),
            "admin.node.key" => Self::op_admin_node_key(ctx, actor, &params),
            "admin.stats" => Self::op_admin_stats(ctx, actor),

            // --- Forge Credentials ---
            "admin.forge.key.create" => Self::op_forge_key_create(ctx, actor, &params),
            "admin.forge.key.revoke" => Self::op_forge_key_revoke(ctx, actor, &params),

            // --- Notary Witness ---
            "witness.put" => Self::op_witness_put(ctx, actor, &params),
            "witness.heads" => Self::op_witness_heads(ctx, actor, &params),

            // --- Worktree Broker ---

            _ => Err(FabError::bad_request(format!("unknown rpc op '{op}'"))),
        }?;

        if !preview
            && (op.starts_with("node.") || matches!(op, "admin.node.hold" | "job.cancel" | "config.set" | "admin.config.set"))
        {
            ctx.engine.ring_dispatch();
        }

        if mutating {
            Self::finalize_mutation(
                ctx,
                actor,
                op,
                idempotency_key.as_deref(),
                &payload_hash,
                &result,
            )?;
        }

        Ok(result)
    }

    /// The answer a replayed key gets: the one its write got, marked replayed.
    fn replayed_answer(store: &dyn FabStore, op: &str, params: &Value, mut cached: Value) -> Result<Value, FabError> {
        let Some(answer) = cached.as_object_mut() else { return Ok(cached) };
        answer.insert("replayed".to_owned(), Value::Bool(true));
        if op == "job.submit" && params.get("kind").and_then(Value::as_str) != Some("LAND") {
            let id = answer.get("job").and_then(Value::as_str).unwrap_or_default();
            let beyond = if store.snapshot().jobs.contains_key(id) { None } else { store.job_beyond_snapshot(id)? };
            if let Some(job) = beyond.as_ref().unwrap_or(store.snapshot()).jobs.get(id) {
                let (state, record) = (json!(job.state), json!(job));
                answer.insert("state".to_owned(), state);
                answer.insert("job_record".to_owned(), record);
            }
        }
        Ok(cached)
    }

    /// A receipt suppresses duplicate effects, not current authorization. Keep
    /// the replay and conflict decisions inside the same store snapshot as the
    /// authority check, and never call the operation handler from here.
    #[allow(clippy::too_many_arguments)] // receipt check binds store, policy, actor, op, params, key, hash
    fn authorized_receipt(
        store: &dyn FabStore,
        policy: &PolicyEngine,
        actor: &str,
        op: &str,
        params: &Value,
        key: &str,
        payload_hash: &str,
    ) -> Result<ReceiptMatch, FabError> {
        let held = store.check_receipt(actor, op, key, payload_hash)?;
        if op == "job.cancel" && !matches!(held, ReceiptMatch::Conflict { .. }) {
            let id = req_str_any(params, &["job", "job_id"])?;
            let beyond = policy.authorize_job(store, actor, op, id, request_project(params))?;
            let job = beyond.as_ref().unwrap_or(store.snapshot()).jobs.get(id)
                .ok_or_else(|| FabError::not_found(format!("job '{id}' not found")))?;
            // A restart drops the process-local receipt cache. The job carries the original
            // cancel receipt, even outside the load window. Replay reports its current state.
            if let Some(cancel) = job.extra.get("cancel_request").filter(|c| c["actor"] == actor && c["key"] == key) {
                if cancel["generation"] != params["generation"] {
                    return Err(FabError::payload_conflict("cancel key reused for a different generation"));
                }
                return Ok(ReceiptMatch::Replay(json!({"job": job_doc(job), "state": job.state, "receipt": cancel["receipt"]})));
            }
        }
        if !matches!(held, ReceiptMatch::New) {
            match op {
                "job.submit" => {
                    let project = req_str(params, "project")?;
                    let repo = req_str(params, "repo")?;
                    policy.authorize(store, actor, op, Some(project), Some(repo))?;
                }
                // A replayed project config.set answers only a caller who may still write that project's config.
                "config.set" if crate::policy::sets_project_config(params) => {
                    policy.authorize(store, actor, "config.write", Some(req_str(params, "project")?), None)?;
                }
                "job.cancel" | "job.resize" => {
                    policy.authorize_job(
                        store,
                        actor,
                        "job.cancel",
                        req_str_any(params, &["job", "job_id"])?,
                        request_project(params),
                    )?;
                }
                "job.priority" => {
                    policy.authorize_job(store, actor, "job.submit", req_str_any(params, &["job", "job_id"])?, request_project(params))?;
                }
                _ => {}
            }
        }
        Ok(held)
    }

    fn finalize_mutation(
        ctx: &RpcContext<'_>,
        actor: &str,
        op: &str,
        idempotency_key: Option<&str>,
        payload_hash: &str,
        result: &Value,
    ) -> Result<(), FabError> {
        let mut guard = ctx.lock_store()?;
        guard.append_audit(actor, op, payload_hash)?;
        // A submit's receipt was kept in its job's own commit (engine.rs commit_admitted).
        if let Some(key) = idempotency_key.filter(|_| op != "job.submit") {
            guard.record_receipt(actor, op, key, payload_hash, result.clone())?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Core / Identity / Config
    // -----------------------------------------------------------------------

    fn op_whoami(ctx: &RpcContext<'_>, actor: &str) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        let principal = guard
            .get_principal(actor)
            .ok_or_else(|| FabError::unauthorized("principal missing"))?;
        let grants: Vec<&Grant> = guard
            .snapshot()
            .grants
            .iter()
            .filter(|g| g.active() && g.principal == actor)
            .collect();
        let fleet = principal
            .extra
            .get("fleet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.config.domain_id);
        Ok(json!({
            "principal": principal.name,
            "name": principal.name,
            "fleet": fleet,
            "domain_admin": principal.domain_admin,
            "active": principal.active,
            "grants": grants,
            "domain_id": ctx.config.domain_id,
        }))
    }

    fn op_config_get(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        if let Some(project) = params.get("project").and_then(Value::as_str) {
            return Self::op_project_config_get(ctx, actor, project);
        }
        let guard = ctx.lock_store()?;
        if let Some(key) = params.get("key").and_then(Value::as_str) {
            // Single resolver for both `fab config get` and `fab settings get`: live value (`site_settings` or
            // `config.set`), else `fabd.json` (plus any `--settings` overlay) with the exact file path. An unreadable
            // policy file fails loudly whenever no live override is in force — never printing the shipped default.
            let file_res = crate::policy_file::read_value_with_file(ctx.config, key);
            let site_res = crate::site_settings::takes(key).then(|| crate::site_settings::read(ctx.config));
            let live = guard.snapshot().settings.get(key).filter(|v| !v.is_null()).cloned();
            let site_val = site_res
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .and_then(|held| held.get(key))
                .and_then(|v| v.as_ref().ok())
                .cloned();
            let site = site_val.is_some() && (live.is_none() || site_val.as_ref() == live.as_ref());
            let effective_live = if site { site_val } else { live };
            let (value, source, file) = if site {
                (effective_live, Some("fab settings"), ctx.config.site_settings.as_ref().map(|p| p.display().to_string()))
            } else if let Some(v) = effective_live.filter(|v| {
                ctx.config.policy_read.get(key) != Some(v)
                    && (matches!(file_res, Ok(Some(_))) || crate::daemon::built_in(key).as_ref() != Some(v))
            }) {
                let path = match &file_res {
                    Ok(Some((_, p))) => Some(p.display().to_string()),
                    _ => None,
                };
                (Some(v), Some("live"), path)
            } else {
                match file_res {
                    Err(e) => return Err(FabError::internal(format!("unreadable policy file {e}"))),
                    Ok(Some((v, p))) => (Some(v), Some("policy file"), Some(p.display().to_string())),
                    Ok(None) => {
                        if let Some(Err(e)) = site_res {
                            return Err(FabError::internal(format!("unreadable fab settings file {e}")));
                        }
                        (None, None, None)
                    }
                }
            };
            let mut got = json!({ "key": key, "value": value, "source": source, "counts": Self::counts(key) });
            if let Some(f) = file { got["file"] = json!(f); }
            // What fabd goes by until then (null: its default).
            if got["counts"] != "now" && value.as_ref() != ctx.config.policy_read.get(key) { got["in_force"] = json!(ctx.config.policy_read.get(key)); }
            // Nothing sets it and fabd reads it live: the value in force is fabd's own default, the table `config set` checks.
            else if value.is_none() { if let Some(def) = crate::daemon::built_in(key) { got["in_force"] = def; } }
            // The value names only the rows an admin changed: what jobs are read by is the whole table.
            if key == crate::job_kinds::TABLE_KEY { got["effective"] = crate::job_kinds::Table::read(value.as_ref()).map_err(FabError::bad_request)?.doc_rows(); }
            return Ok(got);
        }
        Ok(json!({ "settings": guard.snapshot().settings }))
    }

    fn op_project_config_get(ctx: &RpcContext<'_>, actor: &str, project: &str) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy.authorize(guard.as_ref(), actor, "config.read", Some(project), None)?;
        let p = guard.snapshot().projects.get(project).ok_or_else(|| FabError::not_found(format!("project {project}")))?;
        let unread = crate::accepts::unread_in(p.extra.get(crate::kind_identity::PROJECT_CONFIG_KEY));
        let doc = crate::project_config::in_force(Some(p));
        let bound = crate::compiler_use::project_slot_max_gb(doc.as_ref(), ctx.config.target_slot_max_gb);
        let mut answer = json!({
            "ok": true, "project": project, "in_force": doc.unwrap_or_else(|| json!({})),
            "ends": p.extra.get(crate::kind_identity::PROJECT_CONFIG_KEY)
                .map(|doc| crate::project_config::ends(doc, crate::project_config::now_s())).unwrap_or_default(),
            "target_slot_max": { "gb": bound.gb, "setting": bound.setting },
            "override": p.extra.get(crate::kind_identity::PROJECT_CONFIG_KEY).cloned().unwrap_or_else(|| json!({})),
            "revision": p.extra.get(crate::kind_identity::PROJECT_CONFIG_REVISION_KEY).and_then(Value::as_u64).unwrap_or(0),
            "doc_hash": p.extra.get(crate::kind_identity::PROJECT_CONFIG_HASH_KEY),
        });
        if !unread.is_empty() { answer["unread"] = json!(unread); }
        Ok(answer)
    }

    fn config_until_zone(cfg: &FabConfig) -> fleetd_infra::time::Zone {
        let view = (|| {
            let path = cfg.fleet_settings.as_deref()?;
            let raw = fleetd_infra::fs::read_regular(path).ok()?;
            let doc: Value = fleetd_infra::json::decode(&raw).ok()?;
            Some(fleetd_infra::settings_until::until_view(doc.as_object()?, crate::project_config::now_s()))
        })();
        fleetd_infra::settings_until::owner_zone(&|key| view.as_ref()?.get(key)?.as_str().map(str::to_owned))
    }

    fn op_project_config_set(ctx: &RpcContext<'_>, actor: &str, project: &str, params: &Value) -> Result<Value, FabError> {
        const ADMIN_SECTIONS: &[&str] = &["land", "staging", "forge"];
        req_str(params, "key")?;
        let whole = match (params.get("doc"), params.get("path")) {
            (Some(doc), None) => Some(doc.clone()).filter(Value::is_object).ok_or_else(|| FabError::bad_request("doc must be an object")).map(Some)?,
            (None, Some(_)) => None,
            _ => return Err(FabError::bad_request("config.set of a project takes doc or path, not both")),
        };
        let until = match params.get("until") {
            None | Some(Value::Null) => None,
            Some(_) if whole.is_some() => return Err(FabError::bad_request("until ends one setting: write it by path, not in a whole doc")),
            Some(raw) => {
                let raw = raw.as_str().ok_or_else(|| FabError::bad_request("until must be 30m, 2h, 1d or an ISO instant"))?;
                Some(fleetd_infra::settings_until::parse_until(raw, crate::project_config::now_s(), &Self::config_until_zone(ctx.config)).map_err(FabError::bad_request)?)
            }
        };
        let base = match params.get("base_revision") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| FabError::bad_request("base_revision must be a whole number"))?),
        };
        let mut guard = ctx.lock_store()?;
        ctx.policy.authorize(guard.as_ref(), actor, "config.write", Some(project), None)?;
        let held = guard.snapshot().projects.get(project).ok_or_else(|| FabError::not_found(format!("project {project}")))?;
        let empty = json!({});
        let old = held.extra.get(crate::kind_identity::PROJECT_CONFIG_KEY).unwrap_or(&empty);
        let doc = match whole {
            Some(doc) => doc,
            None => {
                let value = params.get("value").ok_or_else(|| FabError::bad_request("missing 'value' (null clears the setting)"))?;
                crate::project_config::with_setting(old, req_str(params, "path")?, value, until.as_ref().map(|(at, _)| *at))?
            }
        };
        crate::project_config::check(&doc)?;
        let (_, hash) = crate::kind_identity::project_config_row(&doc)?;
        let current = held.extra.get(crate::kind_identity::PROJECT_CONFIG_REVISION_KEY).and_then(Value::as_u64).unwrap_or(0);
        let moved: Vec<&str> = ADMIN_SECTIONS.iter().copied().filter(|s| doc.get(s) != old.get(s)).collect();
        if !moved.is_empty() && !guard.get_principal(actor).is_some_and(|p| p.domain_admin) {
            let land_ok = PolicyEngine::holds_settings_write(guard.as_ref(), actor)
                || PolicyEngine::holds_land_on_project(guard.as_ref(), actor, project);
            let blocked: Vec<&str> = moved.into_iter().filter(|s| !(*s == "land" && land_ok)).collect();
            if !blocked.is_empty() {
                let why = if blocked.as_slice() == ["land"] {
                    format!(
                        "land of a project config takes job.land, settings.write, or a domain admin beside config.write{}",
                        PolicyEngine::grant_hint(guard.as_ref(), actor, "job.land", Some(project), None),
                    )
                } else {
                    format!(
                        "{} of a project config takes a domain admin beside config.write{}",
                        blocked.join(", "),
                        PolicyEngine::admin_hint(guard.as_ref(), actor),
                    )
                };
                return Err(FabError::forbidden(why));
            }
        }
        crate::accepts::refuse_unread_config(&doc, old)?;
        let unread = crate::accepts::unread_in(Some(&doc));
        let told = |mut answer: Value| {
            if !unread.is_empty() { answer["unread"] = json!(unread); }
            answer
        };
        let held_hash = held.extra.get(crate::kind_identity::PROJECT_CONFIG_HASH_KEY).and_then(Value::as_str);
        if current > 0 && held_hash == Some(hash.as_str()) && base.is_none_or(|b| b == current) {
            return Ok(told(json!({ "ok": true, "project": project, "revision": current, "replayed": false,
                "unchanged": format!("config of {project}: revision {current}, byte for byte") })));
        }
        if let Some(b) = base.filter(|b| *b != current) {
            return Err(FabError::conflict(format!("REVISION_CONFLICT: base_revision {b}, current revision is {current}")));
        }
        let revision = current + 1;
        let p = guard.snapshot_mut().projects.get_mut(project).ok_or_else(|| FabError::not_found(format!("project {project}")))?;
        p.extra.insert(crate::kind_identity::PROJECT_CONFIG_KEY.to_owned(), doc);
        p.extra.insert(crate::kind_identity::PROJECT_CONFIG_REVISION_KEY.to_owned(), json!(revision));
        p.extra.insert(crate::kind_identity::PROJECT_CONFIG_HASH_KEY.to_owned(), json!(hash));
        guard.commit()?;
        let mut wrote = json!({ "ok": true, "project": project, "revision": revision, "doc_hash": hash, "replayed": false });
        if let Some((_, iso)) = until { wrote["until"] = json!(iso); }
        Ok(told(wrote))
    }

    fn op_config_set(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        if crate::policy::sets_project_config(params) {
            let project = req_str(params, "project")?;
            return Self::op_project_config_set(ctx, actor, project, params);
        }
        if params.get("until").is_some_and(|v| !v.is_null()) {
            return Err(FabError::bad_request("until ends a project's own setting (config.set {project, path, value, until, key}); a service-wide key has no end here, so nothing was written"));
        }
        let key = req_str(params, "key")?;
        let value = params
            .get("value")
            .cloned()
            .ok_or_else(|| FabError::bad_request("missing 'value'"))?;
        let why = params.get("because").or_else(|| params.get("why")).and_then(Value::as_str).unwrap_or("");
        // Null puts a key back to its default, but for the one key it is a value of: the calm bar's "off".
        if value.is_null() && key != crate::gate_calm::RUNQ_KEY { return Self::put_back(ctx, key, Some((actor, why))); }
        Self::put_setting(ctx, key, value, Some((actor, why)))
    }

    /// Take one service-wide setting back to fabd's default, out of fabd.json (an admin's config.set of null: `by`) or once
    /// the fab settings file no longer holds it (None). The live readers take the default at once, whatever this fabd started
    /// with; a key only a start reads follows at the next one, as a set of it does.
    pub(crate) fn put_back(ctx: &RpcContext<'_>, key: &str, by: Option<(&str, &str)>) -> Result<Value, FabError> {
        Self::refuse_the_doors(key)?;
        let written = match by {
            None => None,
            Some((actor, why)) => {
                let guard = ctx.lock_store()?;
                Self::may_set(ctx, guard.as_ref(), actor)?;
                Some(crate::policy_file::write(ctx.config, key, None, actor, why, guard.snapshot().settings.get(key).filter(|v| !v.is_null()))?)
            }
        };
        let default = crate::daemon::built_in(key);
        if let Some(v) = default.clone() {
            Self::put_setting(ctx, key, v, None)?;
        } else {
            let mut guard = ctx.lock_store()?;
            // Null, not absent: a live reader falls back from an absent key to the value this start read (live_setting).
            guard.snapshot_mut().settings.insert(key.to_owned(), Value::Null);
            guard.commit()?;
        }
        Ok(json!({ "key": key, "value": default, "was": written.as_ref().and_then(|w| w.old.clone()),
            "file": written.as_ref().map(|w| w.file.display().to_string()), "ledger": written.and_then(|w| w.ledger).map(|p| p.display().to_string()) }))
    }

    /// The door writes its keys into fabd.json from their fleet settings at each pass (crate::fabd_node::door_setting), so a
    /// config.set of one would revert there: the durable tweak is the fleet setting.
    fn refuse_the_doors(key: &str) -> Result<(), FabError> {
        let Some(s) = crate::fabd_node::door_setting(key) else { return Ok(()) };
        Err(FabError::bad_request(format!(
            "{key} is written into fabd.json by the fab node door from the fleet setting {s}: `fleet settings set {s} VALUE --because WHY` (the door's next pass restarts fabd with it); a config.set of it would revert at that pass")))
    }

    /// Service-wide fab settings require a domain admin or an explicit `settings.write` grant
    /// (`SERVICE_WIDE_CAPS`); project-scoped `config.write` never opens service-wide settings.
    fn may_set(ctx: &RpcContext<'_>, store: &dyn FabStore, actor: &str) -> Result<(), FabError> {
        ctx.policy.ensure_settings_writer(store, actor)
    }

    /// Judge one service-wide setting and put it in force: an admin's config.set (`by`: who and why), which fabd.json keeps, or
    /// a value the fab settings file holds (None, crate::site_settings), which that file keeps.
    pub(crate) fn put_setting(ctx: &RpcContext<'_>, key: &str, value: Value, by: Option<(&str, &str)>) -> Result<Value, FabError> {
        let mut toggle_update: Option<(&str, bool)> = None;
        let mut disk_flag_update: Option<(&str, bool)> = None;
        let (mut job_tmp_min_mb_update, mut disk_full_requeue_update, mut bash_cold_kinds) = (None, None, None);
        let mut memory_own: Option<(&str, u64)> = None;
        Self::refuse_the_doors(key)?;
        match key {
            crate::claim_pool::MEMORY_CLAIM_SHARE => crate::claim_pool::validate_memory_claim_share(&value).map_err(FabError::bad_request)?,
            "placement.memory_claims_used" => {
                toggle_update = Some((key, crate::node_runner::validate_memory_claims_used(&value)?));
            }
            "placement.memory_claims"
            | "placement.scratch_family_prior"
            | crate::compiler_use::BASH_COLD_SCOPE
            | "placement.memory_family_prior"
            | "placement.learned_memory" => {
                let b = value
                    .as_bool()
                    .ok_or_else(|| FabError::bad_request(format!("policy.{key} must be true or false")))?;
                toggle_update = Some((key, b));
            }
            crate::engine::MEASURED_CLAIM | crate::engine::CLAIM_SETTLE | crate::engine::CLAIM_GROWTH | crate::engine::CLAIM_GROWTH_MAX_GB | crate::engine::CREDITS_WRITTEN => {
                crate::engine::validate_claim_setting(key, &value).map_err(FabError::bad_request)?;
            }
            crate::engine::OVERCOMMIT_MAX | crate::engine::IDLE_FLOOR_PCT | crate::engine::PIN_HOLD_OVERCOMMIT | crate::CLIENT_KEEP_KINDS => {
                crate::daemon::apply_site_setting(&mut ctx.config.clone(), key, value.clone()).map_err(FabError::bad_request)?;
            }
            crate::engine::LEARNED_CLAIMS | crate::engine::LEARN_BY_TESTS | crate::engine::LEARNED_CLAIM_PRIOR_RUNS => {
                crate::engine::validate_learned_claim_setting(key, &value).map_err(FabError::bad_request)?;
            }
            crate::this_computer::SETTING => { crate::this_computer::parse(&value).map_err(FabError::bad_request)?; }
            crate::job_view::MODE_KEY | crate::job_view::PATHS_KEY => crate::job_view::validate(key, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?,
            crate::job_tmp::MAX_GB | crate::job_tmp::NODE_PCT | crate::job_tmp::FULL_HOLD_S => {
                crate::job_tmp::validate(key, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?;
            }
            crate::engine::SCRATCH_UNSEEN_FLOOR | crate::engine::SCRATCH_ASK_STANDS | crate::engine::MEMORY_ASK_STANDS if !value.is_boolean() => {
                return Err(FabError::bad_request(format!("policy.{key} must be true or false")));
            }
            crate::engine::SLOT_IDLE_PROBE | crate::engine::DISK_OVERFLOW | crate::engine::SPILL_IDLE_WARM | crate::engine::SPILL_FREES_SLOT | crate::engine::SLOT_PICK_WARM if !value.is_boolean() => {
                return Err(FabError::bad_request(format!("policy.{key} must be true or false")));
            }
            crate::engine::DISK_OVERFLOW_KEEP_GB if !value.is_u64() => {
                return Err(FabError::bad_request(format!("policy.{key} must be a whole number of GiB")));
            }
            crate::engine::SPILL_WARM_WAIT_S | crate::engine::WARM_KIND_EXTRA_MAX_S if !value.is_u64() => {
                return Err(FabError::bad_request(format!("policy.{key} must be a whole number of seconds")));
            }
            crate::engine::OVERFLOW_MAX_FSYNC_MS if !value.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) => {
                return Err(FabError::bad_request(format!("policy.{key} must be a number of milliseconds, at least 0")));
            }
            crate::engine::OVERFLOW_HEALTH_FILE if !value.is_string() => {
                return Err(FabError::bad_request(format!("policy.{key} must be a path (\"\": space alone decides)")));
            }
            crate::engine::DISK_OVERFLOW_KEEPS => {
                crate::engine::parse_overflow_keeps(&value).map_err(FabError::bad_request)?;
            }
            crate::node_gc::GC_CACHE_HOLD => {
                crate::node_gc::parse_cache_hold(&value).map_err(FabError::bad_request)?;
            }
            crate::node_gc::GC_JOB_ROOM_NO_EXIT_H
            | crate::node_gc::GC_JOB_ROOM_GREEN_H
            | crate::node_gc::GC_JOB_ROOM_RED_H => {
                value.as_u64().filter(|n| *n <= crate::node_gc::GC_OUT_MAX)
                    .ok_or_else(|| FabError::bad_request(format!("policy.{key} must be a whole number from 0 to {}", crate::node_gc::GC_OUT_MAX)))?;
            }
            crate::incremental::SETTING => {
                crate::incremental::validate(&value).map_err(FabError::bad_request)?;
            }
            crate::engine::RUSTC_RAM_TEMPS if !value.is_u64() => {
                return Err(FabError::bad_request(format!("policy.{key} must be a whole number of GiB (0: off)")));
            }
            crate::engine::SPARE_CHECKOUTS if !value.is_u64() => {
                return Err(FabError::bad_request(format!("policy.{key} must be a whole number of checkouts (0: off)")));
            }
            crate::engine::SCRATCH_SEED_FILE if !value.is_string() => {
                return Err(FabError::bad_request(format!("policy.{key} must be a path (\"\" seeds nothing)")));
            }
            "placement.disk_claims" | "placement.learned_scratch" | "placement.disk_claims_written" => {
                let b = value.as_bool().ok_or_else(|| FabError::bad_request(format!("policy.{key} must be true or false")))?;
                disk_flag_update = Some((key, b));
            }
            crate::compiler_use::BASH_COLD_KINDS => {
                bash_cold_kinds = Some(crate::compiler_use::parse_bash_cold_kinds(&value).map_err(FabError::bad_request)?);
            }
            crate::compiler_use::NET_MARGIN => {
                crate::compiler_use::parse_net_margin(&value).map_err(FabError::bad_request)?;
            }
            crate::compiler_use::MEMORY_OWN_RUNS | crate::compiler_use::MEMORY_OWN_HEADROOM => {
                memory_own = Some((key, crate::compiler_use::parse_memory_own(key, &value).map_err(FabError::bad_request)?));
            }
            "placement.job_tmp_min_mb" => {
                job_tmp_min_mb_update = Some(crate::node_runner::validate_job_tmp_min_mb(&value)?);
            }
            "job.disk_full_requeue" => {
                disk_full_requeue_update = Some(value.as_bool().ok_or_else(|| FabError::bad_request("policy.job.disk_full_requeue must be true or false"))?);
            }
            "ci.shell_compiler_use" => {
                let raw = value.as_str().ok_or_else(|| FabError::bad_request("ci.shell_compiler_use must be one of none, read"))?;
                crate::compiler_use::ShellCompilerUse::parse(raw).map_err(FabError::bad_request)?;
            }
            "ci.compiler_use_default" => {
                let raw = value.as_str().ok_or_else(|| FabError::bad_request("ci.compiler_use_default must be one of auto, none"))?;
                crate::compiler_use::CompilerUseDefault::parse(raw).map_err(FabError::bad_request)?;
            }
            "ci.target_slot_max_gb" => return Err(FabError::bad_request(
                "ci.target_slot_max_gb is a project config setting: config.set {project, path: ci.target_slot_max_gb, value: N, key} with until for a trial; the service-wide bound is job.target_slot_max_gb")),
            crate::engine::REQUIRE_REPO_TOOLCHAIN if !value.is_boolean() => return Err(FabError::bad_request(format!("{key} must be true or false"))),
            "placement.pack_first" | crate::engine::FLOOR_READS_MEASURED if !value.is_boolean() => return Err(FabError::bad_request(format!("policy.{key} must be true or false"))),
            crate::engine::REQUIRE_TEST_NEEDS if !value.is_boolean() => return Err(FabError::bad_request(format!("{key} must be true or false"))),
            "node.pin_patience_s" | "node.pinned_drain_max_hold_s" | crate::engine::idle_claims::PIN_BACKFILL_S if !value.is_u64() => return Err(FabError::bad_request(format!("{key} must be a nonnegative whole number"))),
            "placement.preempt_max_age_s" | "placement.gate_preempt_max" if !value.is_u64() => return Err(FabError::bad_request(format!("{key} must be a nonnegative whole number (gate_preempt_max 0: unlimited)"))),
            k if crate::daemon::retired_why(k).is_some() => return Err(FabError::bad_request(format!("{k} is not a setting any more: {}", crate::daemon::retired_why(k).unwrap_or_default()))),
            k if crate::reserves::validate(k, &value).is_some() => crate::reserves::validate(k, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?,
            k if crate::job_kinds::validate(k, &value).is_some() => crate::job_kinds::validate(k, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?,
            k if crate::light_node::validate(k, &value).is_some() => crate::light_node::validate(k, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?,
            k if crate::engine::validate_link_setting(k, &value).is_some() => crate::engine::validate_link_setting(k, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?,
            "placement.io_settle_s" if !value.is_u64() => return Err(FabError::bad_request("placement.io_settle_s must be a nonnegative whole number of seconds (0: off)")),
            k if k == fleetd_infra::settings_spec::fab::JOB_SANDBOX.key && !fleetd_infra::settings_spec::fab::JOB_SANDBOX.kind.admissible(&value) => return Err(FabError::bad_request("job.sandbox must be none or bwrap")),
            k if k == fleetd_infra::settings_spec::fab::JOB_SANDBOX_NETWORK.key && !fleetd_infra::settings_spec::fab::JOB_SANDBOX_NETWORK.kind.admissible(&value) => return Err(FabError::bad_request("job.sandbox_network must be shared or none")),
            k if k == fleetd_infra::settings_spec::fab::PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT.key && !fleetd_infra::settings_spec::fab::PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT.kind.admissible(&value) => return Err(FabError::bad_request("placement.admit_io_pressure_max_pct must be 0..=100")),
            k if k == fleetd_infra::settings_spec::fab::READ_PAGE_ROWS.key && !fleetd_infra::settings_spec::fab::READ_PAGE_ROWS.kind.admissible(&value) => return Err(FabError::bad_request("read.page_rows must be an integer in 1..=100000")),
            crate::node_runner::CACHE_CREDIT_PRESSURE if crate::node_runner::cache_credit_pressure(Some(&value)).is_none() => return Err(FabError::bad_request(format!("{key} must be 0..=100"))),
            k if crate::door_bridge::validate(k, &value).is_some() => crate::door_bridge::validate(k, &value).unwrap_or(Ok(())).map_err(FabError::bad_request)?,
            crate::node_runner::TASKS_MAX if !value.as_u64().is_some_and(|n| n <= crate::node_runner::MAX_TASKS_MAX) => return Err(FabError::bad_request(format!("{key} must be a whole number from 0 to {} (0: no bound)", crate::node_runner::MAX_TASKS_MAX))),
            "fab.land_reserve" => { crate::daemon::parse_reserve_words::<u32>(key, &value).map_err(FabError::bad_request)?; }
            "fab.land_disk_reserve_gb" => { crate::daemon::parse_reserve_words::<u64>(key, &value).map_err(FabError::bad_request)?; }
            "disk.work_path" if !value.is_string() => return Err(FabError::bad_request("disk.work_path must be a string")),
            "disk.work_warn_pct" | "disk.work_refuse_pct" if !value.as_u64().is_some_and(|n| n <= 100) => return Err(FabError::bad_request(format!("{key} must be an integer in 0..=100"))),
            "placement.rank_tie_margin" if !value.as_f64().is_some_and(|f| f.is_finite() && (0.0..1.0).contains(&f)) => return Err(FabError::bad_request("policy.placement.rank_tie_margin must be a fraction from 0 to under 1 (0: measured work alone decides)")),
            "job.silence_s" | "job.silence_busy_cpu_s" | "job.silence_declared_max_s" | "job.service_idle_held_s" if !value.is_u64() => return Err(FabError::bad_request(format!("policy.{key} must be a non-negative integer"))),
            "job.silent_snapshot_bytes" if !value.as_u64().is_some_and(|n| n >= 1024) => return Err(FabError::bad_request("policy.job.silent_snapshot_bytes must be an integer >= 1024")),
            // The grant round's settings, judged as the policy file's are (crate::grant_release::apply_policy_entry) and read
            // live by the next round (JobEngine::grant_policy): a value the round cannot use is refused, never stored.
            k if crate::grant_release::live_key(k) => {
                let mut probe = ctx.config.grant_policy.clone();
                crate::grant_release::apply_policy_entry(&mut probe, k, &value).map_err(FabError::bad_request)?;
            }
            k if crate::gate_calm::live_key(k) => {
                let mut probe = ctx.config.gate_calm.clone();
                if !crate::gate_calm::apply_policy_entry(&mut probe, k, &value).map_err(FabError::bad_request)? {
                    return Err(FabError::bad_request(format!("{k} is no calm-gate setting")));
                }
            }
            // Judged as the config file's are (crate::placement_health::apply_policy_entry) and read live by the next sweep.
            k if crate::placement_health::live_key(k) => {
                let mut probe = ctx.config.placement_health.clone();
                if !crate::placement_health::apply_policy_entry(&mut probe, k, &value).map_err(FabError::bad_request)? {
                    return Err(FabError::bad_request(format!("{k} is no placement-health or booking backlog setting")));
                }
            }
            "read.waits_window_s" | "read.waits_window_max_s" if !value.as_u64().is_some_and(|n| n >= 1) => {
                return Err(FabError::bad_request(format!("policy.{key} must be a whole number of seconds >= 1")));
            }
            "artifact.error_exit" if crate::parse_artifact_error_exit(&value).is_none() => {
                return Err(FabError::bad_request("policy.artifact.error_exit must be an exit code in 1..=254"));
            }
            _ => {}
        }
        let mut guard = ctx.lock_store()?;
        if let Some((actor, _)) = by { Self::may_set(ctx, guard.as_ref(), actor)?; }
        if key == crate::engine::DISK_OVERFLOW_KEEPS {
            if let Some(stray) = crate::engine::overflow_keeps_strays(&value, &guard.snapshot().nodes) { return Err(FabError::bad_request(stray)); }
        }
        // Durable first (crate::policy_file): the store keeps these settings for the process only, so a value fabd's
        // policy file does not hold came back as the file's at the next restart. Refused here, nothing changes.
        let written = by.map(|(actor, why)| crate::policy_file::write(ctx.config, key, Some(&value), actor, why, guard.snapshot().settings.get(key))).transpose()?;
        guard.snapshot_mut().settings.insert(key.to_owned(), value.clone());
        guard.commit()?;
        if key == "placement.gate_keeps_width" { ctx.engine.refresh_grant_classes(guard.snapshot())?; }
        drop(guard);
        if let Some((k, enabled)) = toggle_update { ctx.engine.set_placement_toggle(k, enabled)?; }
        if let Some(count) = bash_cold_kinds { ctx.engine.set_bash_cold_prior_kinds(count)?; }
        if let Some((k, n)) = memory_own { ctx.engine.set_memory_own(k, n)?; }
        if let Some((k, enabled)) = disk_flag_update { ctx.engine.set_disk_policy_flag(k, enabled)?; }
        if let Some(mb) = job_tmp_min_mb_update { ctx.engine.set_job_tmp_min_mb(mb); }
        if let Some(enabled) = disk_full_requeue_update { ctx.engine.set_disk_full_requeue(enabled); }
        let Some(written) = written else { return Ok(json!({ "key": key, "value": value })) };
        Ok(json!({ "key": key, "value": value, "counts": Self::counts(key), "was": written.old, "file": written.file.display().to_string(),
            "ledger": written.ledger.map(|p| p.display().to_string()) }))
    }

    fn op_project_onboard(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params
            .get("repo")
            .and_then(Value::as_str)
            .unwrap_or(project);
        let desc = params
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut guard = ctx.lock_store()?;
        let repo_key = format!("{project}/{repo}");
        if guard.snapshot().projects.contains_key(project) && guard.snapshot().repos.contains_key(&repo_key)
            && ONBOARD_HELD_CAPS.iter().all(|cap| ctx.policy.holds_grant(guard.as_ref(), actor, cap, Some(project), Some(repo)))
        {
            return Ok(json!({ "project": project, "repo": repo_key, "onboarded": false, "existing": true }));
        }
        ctx.policy
            .authorize(guard.as_ref(), actor, "project.onboard", None, None)?;
        Self::not_removed(guard.snapshot(), project)?;
        let ts = now_ms();
        guard
            .snapshot_mut()
            .projects
            .entry(project.to_owned())
            .or_insert_with(|| Project {
                name: project.to_owned(),
                description: desc.to_owned(),
                created_ms: ts,
                extra: BTreeMap::new(),
            });
        guard
            .snapshot_mut()
            .repos
            .entry(repo_key.clone())
            .or_insert_with(|| Repo {
                project: project.to_owned(),
                name: repo.to_owned(),
                default_branch: "main".to_owned(),
                created_ms: ts,
                extra: BTreeMap::new(),
            });
        guard.commit()?;
        Ok(json!({ "project": project, "repo": repo_key, "onboarded": true }))
    }

    fn op_member_onboard(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let (project, seat, login) = (req_str(params, "project")?, req_str(params, "seat")?, req_str(params, "login")?);
        // Where the front found the registered checkout's main (ci.shared_base by itself). One not taken stops no first test.
        let origin = params.get("origin").and_then(Value::as_str).filter(|o| crate::project_config::first_test_origin(o));
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        // Only the trusted front has the box's settings and enrollment records. Require its prefix, not a
        // daemon default (one domain can serve several boxes), and never mint rights on a nonliteral route.
        if !crate::route_read::literal_project(project, req_str(params, "reserved_prefix")?) {
            return Err(FabError::forbidden(format!("box routing does not preserve '{project}'. Next: an admin checks its mapping ({ADD_BY_HAND})")));
        }
        let holder = guard.principal_for_key(login).ok_or_else(|| FabError::forbidden(
            "the box's shared fab login is not enrolled here. Next: an admin enrolls it (fabd admin principal.add)"))?;
        let fleet = holder.extra.get("fleet").and_then(Value::as_str).unwrap_or("").to_owned();
        let holder = holder.name.clone();
        let open = ctx.config.extra.get("onboard.fleets").and_then(Value::as_array).is_some_and(|l| l.iter().any(|f| f.as_str() == Some(&fleet)));
        if !open {
            return Err(FabError::forbidden(format!("first tests add no project here: fabd_node.onboard_fleets does not name '{fleet}', the fleet of the box's shared login. \
                Next: the owner adds it, or an admin adds the project by hand ({ADD_BY_HAND})")));
        }
        let at_ms = now_ms();
        let snap = guard.snapshot();
        let repo_key = format!("{project}/{project}");
        if snap.projects.contains_key(project) || snap.repos.contains_key(&repo_key) {
            if snap.projects.contains_key(project) && !snap.repos.contains_key(&repo_key) {
                return Err(FabError::forbidden(format!("the project '{project}' exists without its repo; a first test adds none. Next: an admin checks the repo ({ADD_BY_HAND})")));
            }
            if snap.projects.contains_key(project) && ONBOARD_HELD_CAPS.iter().all(|cap| ctx.policy.holds_grant(guard.as_ref(), &holder, cap, Some(project), Some(project))) {
                return Ok(json!({ "project": project, "repo": repo_key, "onboarded": false, "existing": true }));
            }
            // A first test made this project: its record is here, so a restore after a forget (op_member_take_back
            // revoked them, the project, its repo and its record stayed) gives the rights again on this first test.
            // Only what that forget took comes back: a right an admin revoked by hand stayed revoked.
            let onboarded = snap.projects.get(project).and_then(|p| p.extra.get(ONBOARDED_KEY)).is_some();
            let forgot = snap.projects.get(project).and_then(|p| p.extra.get(FORGOT_KEY)).cloned();
            let gave: Vec<String> = forgot.as_ref().and_then(|f| f.get("caps")).and_then(Value::as_array).map(|caps| caps.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
            Self::not_removed(snap, project)?;
            if onboarded && !gave.is_empty() {
                let snap = guard.snapshot_mut();
                // The record names this first test's seat, login and time, so a later forget (op_member_take_back)
                // takes back exactly the rights this gave, and only these.
                if let Some(proj) = snap.projects.get_mut(project) {
                    proj.extra.insert(ONBOARDED_KEY.to_owned(), json!({ "seat": seat, "login": holder, "at_ms": at_ms }));
                    // What the forget took is given back, so the mark ends here: a right an admin revokes by hand AFTER
                    // this is not on any list, and the next first test adds none to this project.
                    proj.extra.remove(FORGOT_KEY);
                }
                for cap in ONBOARD_HELD_CAPS.iter().filter(|cap| gave.iter().any(|g| g == *cap)) {
                    Self::hold_grant(snap, Grant {
                        id: format!("gr_{}", hex_encode(&random_bytes::<6>()?)), principal: holder.clone(), capability: (*cap).to_owned(),
                        project: Some(project.to_owned()), repo: Some(project.to_owned()), granted_by: actor.to_owned(), shared: false, revoked: false,
                        created_ms: at_ms, extra: BTreeMap::new(),
                    });
                }
                guard.commit()?;
                eprintln!("fabd: project {project} restored by its first test: seat {seat}, login {holder}, at_ms {at_ms}");
                return Ok(json!({ "project": project, "repo": repo_key, "onboarded": true, "restored": true }));
            }
            return Err(FabError::forbidden(format!("the project '{project}' is here already and the box's shared login lacks a right on it; a first test adds none to it. \
                Next: an admin gives the four rights of a test ({ADD_BY_HAND})")));
        }
        Self::not_removed(snap, project)?;
        let snap = guard.snapshot_mut();
        let record = json!({ "seat": seat, "login": holder, "at_ms": at_ms });
        snap.projects.insert(project.to_owned(), Project {
            name: project.to_owned(), description: String::new(), created_ms: at_ms, extra: BTreeMap::from([(ONBOARDED_KEY.to_owned(), record)]),
        });
        snap.repos.insert(repo_key.clone(), Repo {
            project: project.to_owned(), name: project.to_owned(), default_branch: "main".to_owned(), created_ms: at_ms,
            extra: origin.map(|o| (crate::project_config::REPO_ORIGIN_KEY.to_owned(), json!(o))).into_iter().collect(),
        });
        for cap in ONBOARD_HELD_CAPS {
            Self::hold_grant(guard.snapshot_mut(), Grant {
                id: format!("gr_{}", hex_encode(&random_bytes::<6>()?)), principal: holder.clone(), capability: cap.to_owned(),
                project: Some(project.to_owned()), repo: Some(project.to_owned()), granted_by: actor.to_owned(), shared: false, revoked: false,
                created_ms: at_ms, extra: BTreeMap::new(),
            });
        }
        guard.commit()?;
        eprintln!("fabd: project {project} onboarded by its first test: seat {seat}, login {holder}, at_ms {at_ms}");
        Ok(json!({ "project": project, "repo": repo_key, "onboarded": true }))
    }

    fn op_member_take_back(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let (project, seat) = (req_str(params, "project")?, req_str(params, "seat")?);
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if !crate::route_read::literal_project(project, req_str(params, "reserved_prefix")?) {
            return Err(FabError::forbidden(format!("box routing does not preserve '{project}'. Next: an admin checks its mapping ({ADD_BY_HAND})")));
        }
        let record = guard
            .snapshot()
            .projects
            .get(project)
            .and_then(|p| p.extra.get(ONBOARDED_KEY))
            .cloned();
        let Some(record) = record.filter(|r| matches!(r, Value::Object(_))) else {
            // Never onboarded this way: there is nothing of a first test to take back, and nothing is said to have gone.
            return Ok(json!({ "project": project, "onboarded": false, "took_back": 0, "reason": "never onboarded by a first test" }));
        };
        let at_ms = record.get("at_ms").and_then(Value::as_u64).unwrap_or(0);
        // The record names the login (the principal) the first test's four rights went to, and the time it wrote them at.
        // op_member_onboard writes the record and the four grants in one commit, so a right is one of them only on that
        // login and at that time. An admin's own hand grant (op_grant_add) is the same actor but another login or another
        // time, so it is left; only the first test's four go.
        let login = record.get("login").and_then(Value::as_str);
        let taken = {
            let snap = guard.snapshot_mut();
            let mut caps = Vec::new();
            for g in snap.grants.iter_mut() {
                if !g.revoked && g.granted_by == actor && g.project.as_deref() == Some(project) && ONBOARD_HELD_CAPS.contains(&g.capability.as_str()) && login == Some(g.principal.as_str()) && g.created_ms == at_ms {
                    g.revoked = true;
                    caps.push(g.capability.clone());
                }
            }
            // What went is marked, so the next first test gives back exactly this: a right an admin revoked by hand is not
            // here, and a restore does not undo his revoke.
            if !caps.is_empty() {
                if let Some(proj) = snap.projects.get_mut(project) {
                    proj.extra.insert(FORGOT_KEY.to_owned(), json!({ "caps": caps, "at_ms": at_ms }));
                }
            }
            caps.len()
        };
        guard.commit()?;
        eprintln!("fabd: project {project} forgot: took back {taken} right(s) its first test gave: seat {seat}, at_ms {at_ms}");
        Ok(json!({ "project": project, "onboarded": true, "took_back": taken }))
    }

    /// A name an admin removed comes back only by an admin's own add.
    fn not_removed(snap: &crate::store::StoreSnapshot, project: &str) -> Result<(), FabError> {
        let Some(gone) = snap.removed_projects.get(project) else { return Ok(()) };
        let by = gone["by"].as_str().map(|by| format!(" by {by}")).unwrap_or_default();
        Err(FabError::forbidden(format!("the project '{project}' was removed here on purpose{by}, and a first test does not bring it back. Next: an admin adds it again ({ADD_BY_HAND})")))
    }

    fn op_records_list(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy
            .authorize(guard.as_ref(), actor, "records.read", None, None)?;
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("projects");
        let items = match kind {
            "projects" => json!(guard.snapshot().projects.values().collect::<Vec<_>>()),
            "repos" => json!(guard.snapshot().repos.values().collect::<Vec<_>>()),
            "principals" => json!(guard.snapshot().principals.values().collect::<Vec<_>>()),
            "grants" => json!(guard.snapshot().grants),
            _ => {
                return Err(FabError::bad_request(format!(
                    "unknown records kind '{kind}'"
                )))
            }
        };
        Ok(json!({ "kind": kind, "items": items }))
    }

    // -----------------------------------------------------------------------
    // Sources & Inputs
    // -----------------------------------------------------------------------

    fn op_source_check(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = req_str(params, "repo")?;
        let rev = req_str_any(params, &["tip", "rev"])?;
        {
            let guard = ctx.lock_store()?;
            Self::authorize_any_cap(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["source.read", "source.put"],
                Some(project),
                Some(repo),
            )?;
        }
        // The objects the client asks the store holds (its tip's ancestors, or its tree's objects): strings only, the
        // store bounds how many it reads.
        let objects: Vec<String> = params.get("objects").and_then(Value::as_array)
            .map(|asked| asked.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        ctx.sources.source_check(
            project,
            repo,
            rev,
            ctx.config.pack_threads,
            ctx.config.object_haves_max,
            ctx.config.ancestor_haves_max,
            &objects,
        )
    }

    fn op_source_put(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
        raw_bytes: Option<Vec<u8>>,
    ) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = req_str(params, "repo")?;
        let rev = req_str_any(params, &["tip", "rev"])?;
        {
            let guard = ctx.lock_store()?;
            ctx.policy
                .authorize(guard.as_ref(), actor, "source.put", Some(project), Some(repo))?;
        }
        let data = match raw_bytes {
            Some(bytes) => bytes,
            None => decode_payload_bytes(params)?,
        };
        ctx.sources.source_put(project, repo, rev, &data)
    }

    fn op_input_have(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params.get("repo").and_then(Value::as_str);
        {
            let guard = ctx.lock_store()?;
            Self::authorize_input_op(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["input.read", "input.write"],
                project,
                repo,
            )?;
        }
        if params.get("sha256").is_some() {
            let sha = req_str(params, "sha256")?;
            return ctx.sources.input_have_manifest(project, sha);
        }
        let digests: Vec<String> = params
            .get("digests")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        ctx.sources.input_have(project, &digests)
    }

    fn op_input_check(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params.get("repo").and_then(Value::as_str);
        {
            let guard = ctx.lock_store()?;
            Self::authorize_input_op(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["input.read", "input.write"],
                project,
                repo,
            )?;
        }
        if params.get("sha256").is_some() {
            let sha = req_str(params, "sha256")?;
            let size = params.get("size").and_then(Value::as_u64);
            return ctx.sources.input_check_tar(project, sha, size, ctx.config.input_max_bytes);
        }
        Self::op_input_have(ctx, actor, params)
    }

    fn op_input_put(ctx: &RpcContext<'_>, actor: &str, params: &Value, raw_bytes: Option<Vec<u8>>) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params.get("repo").and_then(Value::as_str);
        {
            let guard = ctx.lock_store()?;
            Self::authorize_input_op(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["input.write"],
                project,
                repo,
            )?;
        }
        let data = match raw_bytes { Some(bytes) => bytes, None => decode_payload_bytes(params)? };
        let digest = params
            .get("digest")
            .or_else(|| params.get("sha256"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| sha256_hex(&data));
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
        let total_size = params
            .get("total_size")
            .or_else(|| params.get("size"))
            .and_then(Value::as_u64)
            .unwrap_or(offset.saturating_add(data.len() as u64));
        if let Some(host) = params.get("data_host_error_host").and_then(Value::as_str) {
            let timed_out = params.get("data_host_timed_out").and_then(Value::as_bool).unwrap_or(false);
            let rpc = params.get("data_host_rpc").and_then(Value::as_str).unwrap_or("input_range");
            let caller_s = params.get("caller_timeout_s").and_then(Value::as_u64);
            let ssh_s = params.get("ssh_timeout_s").and_then(Value::as_u64).unwrap_or(30);
            let detail = params.get("data_host_detail").and_then(Value::as_str).unwrap_or("connection refused");
            return Err(crate::sources::data_host_rpc_error(host, rpc, timed_out, caller_s, ssh_s, detail));
        }
        let mut res = ctx.sources.put_blob_range(project, &digest, offset, total_size, &data)?;
        if let Some(obj) = res.as_object_mut() {
            let held = obj.get("complete").and_then(Value::as_bool).unwrap_or(false);
            let have = obj.get("received_bytes").and_then(Value::as_u64).unwrap_or(0);
            obj.insert("sha256".to_owned(), json!(digest));
            obj.insert("held".to_owned(), json!(held));
            obj.insert("have".to_owned(), json!(have));
        }
        Ok(res)
    }

    fn op_input_blobs(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
        raw_bytes: Option<Vec<u8>>,
    ) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params.get("repo").and_then(Value::as_str);
        {
            let guard = ctx.lock_store()?;
            Self::authorize_input_op(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["input.write"],
                project,
                repo,
            )?;
        }
        let Some(raw_specs) = params.get("blobs").and_then(Value::as_array) else {
            return Err(FabError::bad_request("blobs is [[sha256, size], ...]"));
        };
        if raw_specs.is_empty() {
            return Err(FabError::bad_request("blobs is [[sha256, size], ...]"));
        }
        let mut specs: Vec<(&str, u64)> = Vec::with_capacity(raw_specs.len());
        for item in raw_specs {
            let Some(pair) = item.as_array() else {
                return Err(FabError::bad_request("blobs is [[sha256, size], ...]"));
            };
            if pair.len() != 2 {
                return Err(FabError::bad_request("blobs is [[sha256, size], ...]"));
            }
            let Some(sha) = pair[0].as_str() else {
                return Err(FabError::bad_request("blobs is [[sha256, size], ...]"));
            };
            let Some(size) = pair[1].as_u64() else {
                return Err(FabError::bad_request("blobs is [[sha256, size], ...]"));
            };
            specs.push((sha, size));
        }
        let data = match raw_bytes {
            Some(bytes) => bytes,
            None => decode_payload_bytes(params)?,
        };
        let ranged = params.get("offset").is_some() || params.get("length").is_some();
        if ranged {
            let offset = params
                .get("offset")
                .and_then(Value::as_u64)
                .ok_or_else(|| FabError::bad_request("offset must be a non-negative integer"))?;
            let length = params
                .get("length")
                .and_then(Value::as_u64)
                .ok_or_else(|| FabError::bad_request("length must be a non-negative integer"))?;
            let (blob_sha, blob_size) = specs[0];
            if specs.len() != 1
                || offset.checked_add(length).is_none_or(|end| end > blob_size)
                || data.len() as u64 != length
            {
                return Err(FabError::bad_request(
                    "one blob's offset and length are whole bytes inside its size",
                ));
            }
            let res = ctx.sources.put_blob_range(project, blob_sha, offset, blob_size, &data)?;
            let held = res.get("complete").and_then(Value::as_bool).unwrap_or(false);
            let have = res.get("received_bytes").and_then(Value::as_u64).unwrap_or(0);
            let stored = u64::from(
                held && !res.get("deduplicated").and_then(Value::as_bool).unwrap_or(false),
            );
            return Ok(json!({ "stored": stored, "bytes": length, "have": have, "held": held }));
        }
        let mut expected_total: u64 = 0;
        for &(_, sz) in &specs {
            expected_total = expected_total
                .checked_add(sz)
                .ok_or_else(|| FabError::bad_request("blobs total size overflow"))?;
        }
        if data.len() as u64 != expected_total {
            return Err(FabError::bad_request(format!(
                "input.blobs received {} bytes, expected {expected_total}",
                data.len()
            )));
        }
        let mut cursor = 0usize;
        let mut stored = 0u64;
        for (blob_sha, blob_size) in specs {
            let sz = usize::try_from(blob_size).map_err(|_| {
                FabError::new(crate::ErrorCode::TooLarge, "blob size overflows address space")
            })?;
            let res = ctx
                .sources
                .put_blob_range(project, blob_sha, 0, blob_size, &data[cursor..cursor + sz])?;
            if res.get("complete").and_then(Value::as_bool).unwrap_or(false)
                && !res.get("deduplicated").and_then(Value::as_bool).unwrap_or(false)
            {
                stored += 1;
            }
            cursor += sz;
        }
        Ok(json!({ "stored": stored, "bytes": data.len() }))
    }

    fn op_input_manifest(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
        raw_bytes: Option<Vec<u8>>,
    ) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params.get("repo").and_then(Value::as_str);
        {
            let guard = ctx.lock_store()?;
            Self::authorize_input_op(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["input.write"],
                project,
                repo,
            )?;
        }
        if let Some(bytes) = raw_bytes {
            if let Some(sha) = params.get("sha256").and_then(Value::as_str) {
                return ctx
                    .sources
                    .put_manifest_raw(project, sha, &bytes, ctx.config.input_max_bytes);
            }
            let manifest: Value = serde_json::from_slice(&bytes)?;
            return ctx.sources.put_manifest(project, &manifest);
        }
        let manifest = params
            .get("manifest")
            .ok_or_else(|| FabError::bad_request("missing 'manifest'"))?;
        ctx.sources.put_manifest(project, manifest)
    }

    /// The nodes a drop asks: `only_host`, or every remote one.
    fn input_drop_nodes(
        ctx: &RpcContext<'_>, snap: &crate::store::StoreSnapshot, only_host: Option<&str>,
    ) -> Result<Vec<(String, String, crate::store::NodeRecord)>, FabError> {
        if let Some(h) = only_host {
            let node = snap.nodes.get(h).cloned().ok_or_else(|| FabError::not_found(format!("node '{h}' not found")))?;
            return Ok(vec![(h.to_owned(), Self::node_executor(&node).to_owned(), node)]);
        }
        // A visited computer takes no staged input (crate::visit), so it holds none; asked, it fails, and one
        // failed node keeps the hub copy for good.
        let visits = crate::visit::rows(ctx.config).0;
        Ok(snap.nodes.iter()
            .map(|(h, n)| (h.clone(), Self::node_executor(n).to_owned(), n.clone()))
            .filter(|(_, ex, n)| ex != "local" && !crate::visit::visited(&visits, n))
            .collect())
    }

    /// A drop's refusal, with the live jobs of the project whose input is `sha256` or names it.
    fn name_input_holders(ctx: &RpcContext<'_>, project: &str, sha256: &str, mut err: FabError) -> FabError {
        if err.code != crate::ErrorCode::Conflict { return err; }
        let live: Vec<(String, String)> = {
            let Ok(guard) = ctx.lock_store() else { return err };
            let snap = guard.snapshot();
            snap.jobs.values().filter(|j| j.project == project && j.state.is_live())
                .filter_map(|j| Some((j.job_id.clone(), j.extra.get("input")?.as_str()?.to_owned()))).collect()
        };
        let jobs: Vec<String> = live.into_iter()
            .filter(|(_, input)| input == sha256
                || ctx.sources.read_manifest(project, input).is_ok_and(|raw| String::from_utf8_lossy(&raw).contains(sha256)))
            .map(|(job, _)| job).collect();
        if !jobs.is_empty() { err.message = format!("{}: {}", err.message, jobs.join(", ")); }
        err
    }

    fn op_input_drop_preview(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let sha256 = req_str_any(params, &["sha256", "digest"])?;
        let only_host = params.get("host").or_else(|| params.get("node")).and_then(Value::as_str).filter(|h| !h.is_empty());
        let nodes = {
            let guard = ctx.lock_store()?;
            // The refusal prints the grant for the last right named: input.read is the one a project alone can carry.
            Self::authorize_input_op(guard.as_ref(), ctx.policy, actor, &["job.read", "input.write", "input.read"],
                project, params.get("repo").and_then(Value::as_str))?;
            Self::input_drop_nodes(ctx, guard.snapshot(), only_host)?
        };
        let plan = match ctx.sources.preview_drop_input(project, sha256) {
            Ok(plan) => plan,
            Err(err) if err.code == crate::ErrorCode::Conflict => {
                let err = Self::name_input_holders(ctx, project, sha256, err);
                return Ok(json!({ "ok": true, "project": project, "sha256": sha256, "would_drop": false, "why": err.message }));
            }
            Err(err) => return Err(err),
        };
        let asleep = ctx.node_power.map(|p| p.asleep_nodes()).unwrap_or_default();
        let sleeping: Vec<&str> = nodes.iter()
            .filter(|(_, ex, node)| ex != "local" && ctx.node_gc.is_asleep(ex, node, &asleep))
            .map(|(host, _, _)| host.as_str()).collect();
        Ok(json!({ "ok": true, "project": project, "sha256": sha256, "would_drop": true, "found": plan.found_on_hub,
            "blobs": plan.node_blobs.len(), "shared_blobs_kept": plan.shared_blobs_kept, "asleep": sleeping }))
    }

    fn op_input_drop(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = params.get("repo").and_then(Value::as_str);
        let sha256 = req_str_any(params, &["sha256", "digest"])?;
        let only_host = params
            .get("host")
            .or_else(|| params.get("node"))
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty());
        let target_nodes: Vec<(String, String, crate::store::NodeRecord)> = {
            let guard = ctx.lock_store()?;
            Self::authorize_input_op(
                guard.as_ref(),
                ctx.policy,
                actor,
                &["input.write"],
                project,
                repo,
            )?;
            let snap = guard.snapshot();
            Self::input_drop_nodes(ctx, snap, only_host)?
        };

        // 1. Plan on hub first WITHOUT unlinking anything, acquiring an RAII active-drop fence so concurrent
        //    job submissions referencing this input are refused while remote node drops run (no mutex held across I/O).
        let host_scoped = only_host.is_some();
        let (plan, _drop_guard) = ctx.sources.plan_drop_input(project, sha256)
            .map_err(|err| Self::name_input_holders(ctx, project, sha256, err))?;
        let asleep = ctx
            .node_power
            .map(|p| p.asleep_nodes())
            .unwrap_or_default();
        let mut nodes_doc = serde_json::Map::new();
        let mut total_node_blobs = 0u64;
        let mut total_node_tars = 0u64;
        let mut incomplete_nodes = 0usize;
        if ctx.node_runner.is_remote_enabled() && (!plan.node_blobs.is_empty() || !plan.node_tars.is_empty()) {
            for (host, executor, node) in target_nodes {
                if executor == "local" {
                    continue;
                }
                if ctx.node_gc.is_asleep(&executor, &node, &asleep) {
                    incomplete_nodes += 1;
                    nodes_doc.insert(
                        host,
                        json!({ "status": "asleep", "blobs_removed": 0, "tars_removed": 0 }),
                    );
                    continue;
                }
                if !ctx.node_runner.reaches(&host) {
                    incomplete_nodes += 1;
                    nodes_doc.insert(
                        host,
                        json!({ "status": "unreachable", "blobs_removed": 0, "tars_removed": 0 }),
                    );
                    continue;
                }
                let node_root = node
                    .extra
                    .get("node_root")
                    .and_then(Value::as_str)
                    .filter(|r| !r.is_empty());
                match ctx
                    .node_runner
                    .drop_input_on_node(&host, node_root, &plan.node_blobs, &plan.node_tars)
                {
                    Ok((bn, tn)) => {
                        total_node_blobs = total_node_blobs.saturating_add(bn);
                        total_node_tars = total_node_tars.saturating_add(tn);
                        nodes_doc.insert(
                            host,
                            json!({ "status": "ok", "blobs_removed": bn, "tars_removed": tn }),
                        );
                    }
                    Err(err) => {
                        incomplete_nodes += 1;
                        nodes_doc.insert(
                            host,
                            json!({ "status": "error", "error": err.message, "blobs_removed": 0, "tars_removed": 0 }),
                        );
                    }
                }
            }
        }

        // 2. Unlink hub manifest/tar/blobs ONLY on a full (non---host) drop when every targeted remote node succeeded.
        //    A --host subset drop keeps the hub copy so a subsequent full drop still knows every leaf blob digest for other nodes.
        let complete = incomplete_nodes == 0;
        let hub_kept_host_scoped = host_scoped && plan.found_on_hub;
        let hub_kept_for_retry = !host_scoped && !complete && plan.found_on_hub;
        let (hub_found, manifest_removed, hub_blobs_removed, tar_removed, shared_blobs_kept) =
            if !host_scoped && complete {
                let outcome = ctx.sources.drop_input(project, sha256)?;
                (
                    outcome.found_on_hub,
                    outcome.manifest_removed,
                    outcome.dropped_blobs.len(),
                    outcome.tar_removed,
                    outcome.shared_blobs_kept,
                )
            } else {
                (plan.found_on_hub, false, 0, false, plan.shared_blobs_kept)
            };

        let found = hub_found || total_node_blobs > 0 || total_node_tars > 0;
        Ok(json!({
            "ok": true,
            "complete": complete,
            "hub_kept_for_retry": hub_kept_for_retry,
            "hub_kept_host_scoped": hub_kept_host_scoped,
            "project": project,
            "sha256": sha256,
            "found": found,
            "hub": {
                "manifest_removed": manifest_removed,
                "blobs_removed": hub_blobs_removed,
                "tar_removed": tar_removed,
                "shared_blobs_kept": shared_blobs_kept,
                "kept_for_retry": hub_kept_for_retry,
                "kept_host_scoped": hub_kept_host_scoped,
            },
            "nodes": Value::Object(nodes_doc),
            "node_blobs_removed": total_node_blobs,
            "node_tars_removed": total_node_tars,
        }))
    }

    // -----------------------------------------------------------------------
    // Jobs & Execution
    // -----------------------------------------------------------------------

    /// Authorize an `input.*` op.
    fn authorize_input_op(
        store: &dyn FabStore,
        policy: &PolicyEngine,
        actor: &str,
        input_caps: &[&str],
        project: &str,
        repo: Option<&str>,
    ) -> Result<(), FabError> {
        if let Some(r) = repo.filter(|r| !r.is_empty()) {
            if policy
                .authorize(store, actor, "source.put", Some(project), Some(r))
                .is_ok()
            {
                return Ok(());
            }
            return Self::authorize_any_cap(
                store,
                policy,
                actor,
                input_caps,
                Some(project),
                Some(r),
            );
        }
        Self::authorize_any_cap(store, policy, actor, input_caps, Some(project), repo)
    }

    fn authorize_any_cap(
        store: &dyn FabStore,
        policy: &PolicyEngine,
        actor: &str,
        caps: &[&str],
        project: Option<&str>,
        repo: Option<&str>,
    ) -> Result<(), FabError> {
        let mut last_err = None;
        for cap in caps {
            match policy.authorize(store, actor, cap, project, repo) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            FabError::forbidden(format!("principal '{actor}' lacks required capability"))
        }))
    }

    fn validate_submit_custody(params: &Value) -> Result<(), FabError> {
        if let Some(v) = params.get("keep_on_loss") {
            if !v.is_boolean() {
                return Err(FabError::bad_request("keep_on_loss must be boolean"));
            }
        }
        if let Some(v) = params.get("attached") {
            if !v.is_boolean() {
                return Err(FabError::bad_request("attached must be boolean"));
            }
        }
        Ok(())
    }

    fn take_suite(store: &dyn FabStore, req: &mut SubmitRequest, max_argv_items: usize) -> Result<(), FabError> {
        let config = crate::project_config::in_force(store.snapshot().projects.get(&req.project));
        let config = config.as_ref();
        let suite = req.extra.get("suite").and_then(Value::as_str).filter(|s| !s.is_empty());
        let inherit_kind = req.kind.as_deref().is_none_or(str::is_empty);
        // An explicit suite must exist even if argv and kind are overridden. For older
        // requests with an explicit kind and no suite, preserve the existing kind path.
        let mut selected = suite.is_some() || inherit_kind;
        if selected {
            let suite_kind = crate::kind_identity::suite_kind(config, suite)
                .map_err(|name| FabError::bad_request(format!("REFUSED UNKNOWN_SUITE: {name} (the project's ci.suites has none of that name)")))?;
            if inherit_kind { req.kind = Some(suite_kind); }
        }
        if req.command.is_empty() && req.kind.as_deref() != Some("LAND") {
            if let Some(argv) = crate::kind_identity::suite_argv(config, suite) {
                req.command = argv;
                selected = true;
            }
        }
        if selected {
            let name = crate::kind_identity::suite_name(config, suite).to_owned();
            req.extra.insert("suite".to_owned(), Value::String(name));
        }
        if req.command.len() > max_argv_items {
            return Err(FabError::new(
                crate::ErrorCode::TooLarge,
                format!("REFUSED TOO_LARGE: argv of {} items exceeds operation.max_argv_items ({max_argv_items})", req.command.len()),
            ));
        }
        Ok(())
    }

    /// Check the actual command, including a command inherited from the suite.
    fn refuse_unserved_step_plan(command: &[String]) -> Result<(), FabError> {
        // Only a rerun of an old job whose text is gone carries one: job.get puts each kept text back.
        if let Some(sha) = command.iter().find_map(|arg| crate::spec_text::noted(arg)) {
            return Err(FabError::bad_request(format!(
                "a command argument is the note of a text cut from an old job's spec (sha256 {sha}), and fabd no longer keeps that text: send the command itself; nothing was submitted")));
        }
        if command.first().map(String::as_str) == Some("fab-step-plan") {
            return Err(FabError::new(
                crate::ErrorCode::Invalid,
                "fab-step-plan: this fabd does not run supervised step plans; nothing was submitted",
            ));
        }
        Ok(())
    }

    /// job.submit's params as the request the engine admits (pub: tests submit through the same parse the wire takes).
    pub fn parse_submit_request(params: &Value) -> Result<SubmitRequest, FabError> {
        Self::validate_submit_custody(params)?;
        refuse_unserved_state(params)?;
        refuse_unserved_secrets(params)?;
        crate::accepts::refuse_unread_submit(params)?;
        if let Some(raw_art) = params.get("artifacts").filter(|v| !v.is_null()) {
            let arr = raw_art
                .as_array()
                .ok_or_else(|| FabError::new(crate::ErrorCode::Invalid, "artifacts is a list of paths"))?;
            if arr.iter().any(|v| !v.is_string()) {
                return Err(FabError::new(crate::ErrorCode::Invalid, "artifacts is a list of paths"));
            }
        }
        let mut req: SubmitRequest = serde_json::from_value(params.clone())?;
        crate::engine::validate_artifact_selectors(&req.artifacts)?;
        req.extra.remove(crate::engine::PLACE_ASK_KEY); // fabd's own word
        req.env.remove("FAB_KEY"); // fabd's own word, never a submitter's
        if req.extra.get("supersede_key").is_some_and(|v| !v.is_null() && !v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 512 && s.chars().all(|c| !c.is_control()))) {
            return Err(FabError::bad_request("supersede_key must be one printable line of 1 to 512 characters"));
        }
        if let Some(said) = req.extra.get(crate::engine::overtaken::LANE_HEAD_KEY).filter(|v| !v.is_null()) {
            let kept = crate::engine::overtaken::lane_head_spec(said).map_err(FabError::bad_request)?;
            req.extra.insert(crate::engine::overtaken::LANE_HEAD_KEY.to_owned(), kept);
        }
        req.priority = crate::priority_class(&req.priority).map_err(|why| FabError::new(crate::ErrorCode::Invalid, why))?;
        if let Some(exact) = req.extra.get("cores_exact").filter(|v| !v.is_null()) {
            let reason = exact.as_str().filter(|s| !s.trim().is_empty() && s.chars().count() <= crate::STRICT_REASON_MAX && s.chars().all(fleetd_infra::text::printable));
            let Some(reason) = reason else {
                return Err(FabError::new(crate::ErrorCode::Invalid, format!(
                    "cores_exact must be the exact ask's reason: one printable line of 1 to {} characters", crate::STRICT_REASON_MAX)));
            };
            let reason = reason.trim().to_owned();
            req.extra.insert("cores_exact".to_owned(), json!(reason));
            req.extra.remove("cpu_min_millicores");
            if let Some(res) = req.extra.get_mut("resources").and_then(Value::as_object_mut) { res.remove("cpu_min_millicores"); }
        }
        match req.extra.get("focus") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => return Err(FabError::new(crate::ErrorCode::Invalid,
                "REFUSED SELECT_DECLARATION: focus requires land.select.kind=python-modules, and this fabd serves no native module selector; run the modules by name instead")),
            Some(_) => return Err(FabError::new(crate::ErrorCode::Invalid, "focus must be boolean")),
        }
        if let Some(serves) = req.extra.get("serves").filter(|v| !v.is_null()) {
            let checked = serves_spec(serves)?;
            req.extra.insert("serves".to_owned(), checked);
        }
        if req.extra.get("isolated_home").is_some_and(|v| !v.is_null() && !v.is_boolean()) {
            return Err(FabError::bad_request("isolated_home must be true or false"));
        }
        if let Some(source) = req.extra.get("source") {
            crate::compute_options::validate_source_spec(source).map_err(|e| FabError::bad_request(e.0))?;
            if req.extra.get("isolated_home").and_then(Value::as_bool) != Some(true) {
                return Err(FabError::bad_request("source needs isolated_home"));
            }
            if req.kind.as_deref() == Some("LAND") {
                return Err(FabError::bad_request("independent source currently requires a direct job, not a land supervisor"));
            }
            return Err(FabError::bad_request(
                "REFUSED SOURCE_UNSERVED: this fabd does not lay out an independent source room yet, so the job would run without it; nothing was submitted",
            ));
        }
        if req.extra.get("input").is_some_and(|v| {
            !v.is_null()
                && !v.as_str().is_some_and(|s| {
                    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
        }) {
            return Err(FabError::bad_request("input names a sha256 from input.put"));
        }
        for own in ["placement_quiet", crate::job_kinds::WORD_KEY, crate::job_kinds::KIND_KEY] { req.extra.remove(own); }
        if let Some(placement) = params.get("placement").and_then(Value::as_object) {
            if req.pin_host.is_none() {
                req.pin_host = placement
                    .get("host")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            if !req.strict {
                req.strict = match placement.get("strict") {
                    Some(Value::Bool(b)) => *b,
                    Some(Value::String(s)) => !s.trim().is_empty(),
                    _ => false,
                };
            }
            if let Some(s) = placement.get("strict").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                req.extra.insert("strict_reason".to_owned(), json!(s));
            }
            // `--fallback` lets a pin move to another node when its own has no room, which every pin but a strict one does.
            match placement.get("fallback") {
                None | Some(Value::Null | Value::Bool(false)) => {}
                Some(Value::Bool(true)) if !req.strict => {}
                Some(Value::Bool(true)) => return Err(FabError::bad_request("placement.fallback lets a pin move and placement.strict holds it: ask one")),
                Some(_) => return Err(FabError::bad_request("placement.fallback must be true or false")),
            }
            match placement.get("quiet") {
                None | Some(Value::Bool(false)) => {}
                Some(Value::Bool(true)) => { req.extra.insert("placement_quiet".to_owned(), json!(true)); }
                Some(_) => return Err(FabError::bad_request("placement.quiet must be true or false")),
            }
            // Judged against the live table by the submit (JobEngine::submit_job_with_gate_auth), which names the kinds it knows.
            if let Some(word) = placement.get("work_kind").filter(|v| !v.is_null()) {
                let word = word.as_str().ok_or_else(|| FabError::bad_request("placement.work_kind must be a kind of job.kinds"))?;
                req.extra.insert(crate::job_kinds::WORD_KEY.to_owned(), json!(word));
            }
            if let Some(ex) = placement.get("executor").or_else(|| params.get("executor")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                req.extra.insert("executor".to_owned(), json!(ex));
            }
            if let Some(raw_fl) = placement.get("min_core_speed_milli").filter(|v| !v.is_null()) {
                let fl = raw_fl
                    .as_u64()
                    .filter(|&v| v > 0 && v <= i64::MAX as u64)
                    .ok_or_else(|| FabError::bad_request("placement.min_core_speed_milli must be positive integer thousandths"))?;
                req.extra.insert("min_core_speed_milli".to_owned(), json!(fl));
            } else if let Some(fl) = placement.get("min_core_speed").and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).map(|f| (f * 1000.0).round() as u64).filter(|&v| v > 0) {
                req.extra.insert("min_core_speed_milli".to_owned(), json!(fl));
            }
            // Diagnostic only: the project gate forwarded its default as an ordinary speed flag.
            if let Some(source) = placement.get("min_core_speed_source").filter(|v| !v.is_null()) {
                if source != "project" || !req.extra.contains_key("min_core_speed_milli") {
                    return Err(FabError::bad_request("placement.min_core_speed_source must be project with a speed floor"));
                }
                req.extra.insert("min_core_speed_source".into(), json!("project"));
            }
            if let Some(hard) = placement.get("floor_hard").and_then(Value::as_bool) {
                req.extra.insert("floor_hard".to_owned(), json!(hard));
            } else if req.strict && req.extra.contains_key("min_core_speed_milli") {
                req.extra.insert("floor_hard".to_owned(), json!(true));
            }
            for host in host_list(placement, "exclude_hosts")? {
                if !req.exclude_hosts.contains(&host) { req.exclude_hosts.push(host); }
            }
            let avoid = host_list(placement, crate::engine::AVOID_HOSTS_KEY)?;
            if !avoid.is_empty() { req.extra.insert(crate::engine::AVOID_HOSTS_KEY.to_owned(), json!(avoid)); }
        }
        if let Some(resources) = params.get("resources").and_then(Value::as_object) {
            let milli_to_cores = |v: &Value| -> Option<u32> {
                v.as_u64()
                    .map(|m| m.div_ceil(1000).max(1))
                    .and_then(|c| u32::try_from(c).ok())
            };
            if req.max_cores.is_none() {
                if let Some(c) = resources.get("cpu_millicores").and_then(milli_to_cores) {
                    req.max_cores = Some(c);
                }
            }
            if req.min_cores.is_none() && req.extra.get("cores_exact").is_none_or(Value::is_null) {
                req.min_cores = resources.get("cpu_min_millicores").and_then(milli_to_cores);
            }
            if req.scratch_bytes == 0 {
                if let Some(bytes) = resources.get("scratch_bytes").and_then(Value::as_u64) {
                    req.scratch_bytes = bytes;
                }
            }
            if let Some(w) = resources.get("wall_ms").filter(|v| !v.is_null()) {
                let ms = w
                    .as_u64()
                    .ok_or_else(|| FabError::bad_request("resources.wall_ms must be a non-negative integer"))?;
                if ms > 0 {
                    req.extra.insert("wall_ms".to_owned(), json!(ms));
                    if req.timeout_secs.is_none() {
                        req.timeout_secs = Some(ms.div_ceil(1000).max(1));
                    }
                }
            }
        }
        // A job's threads are the cores it is granted, so its thread ceiling is a ceiling on those.
        if let Some(v) = params.get("threads_max").filter(|v| !v.is_null()) {
            let most = v.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
                .ok_or_else(|| FabError::bad_request("threads_max must be a positive whole number"))?;
            if req.extra.get("cores_exact").is_some_and(|v| !v.is_null()) && req.max_cores.is_some_and(|c| c > most) {
                return Err(FabError::bad_request(format!("threads_max {most} is under the exact cores the job asks: ask {most} cores")));
            }
            req.max_cores = Some(req.max_cores.map_or(most, |c| c.min(most)));
            req.min_cores = req.min_cores.map(|c| c.min(most));
        }
        if req.extra.get("cores_exact").and_then(Value::as_str).is_some() {
            // The flat min_cores and the nested floor are both elastic inputs.
            req.min_cores = req.max_cores;
        }
        crate::requirements::validate(&req)?;
        Ok(req)
    }

    fn resolve_and_authorize_sandbox_caps(
        ctx: &RpcContext<'_>,
        store: &dyn FabStore,
        actor: &str,
        req: &mut SubmitRequest,
        params: &Value,
    ) -> Result<bool, FabError> {
        let declared_reqs = crate::requirements::declared_list(req)?;
        let unsandboxed_req = crate::requirements::unsandboxed_ask(&declared_reqs);
        if unsandboxed_req == Some(crate::requirements::USERNS_ASK) {
            return Err(FabError::bad_request(format!(
                "{}. {WAY}.",
                crate::requirements::UNSANDBOXED_USERNS_WHY,
                WAY = crate::requirements::UNSANDBOXED_USERNS_WAY
            )));
        }
        if declared_reqs.iter().any(|r| r == crate::requirements::USER_MANAGER_ASK) || params.get("user_manager").and_then(Value::as_bool).unwrap_or(false) {
            return Err(FabError::bad_request(format!("{}.", crate::requirements::USER_MANAGER_GONE)));
        }
        let unsandboxed = unsandboxed_req.is_some()
            || params.get("unsandboxed").and_then(Value::as_bool).unwrap_or(false);
        if unsandboxed
            && !ctx.policy.holds_grant(
                store,
                actor,
                "job.unsandboxed",
                Some(&req.project),
                Some(&req.repo),
            )
        {
            let ask = unsandboxed_req.unwrap_or("unsandboxed");
            return Err(FabError::forbidden(format!(
                "--require {ask} runs the job with no sandbox around it, so it can start its own: it needs the explicit grant job.unsandboxed on this repo, which `*` does not carry: {}",
                crate::requirements::GRANT_GIVEN_BY
            )));
        }
        if declared_reqs.iter().any(|r| r == crate::requirements::USERNS_SANDBOXED_ASK)
            || params.get("userns").and_then(Value::as_bool).unwrap_or(false)
        {
            if !ctx.policy.holds_grant(store, actor, "job.userns", Some(&req.project), Some(&req.repo)) {
                return Err(FabError::forbidden(format!(
                    "--require {} lets the job start a sandbox of its own inside fabd's, as a browser does, with capabilities in its own user namespace: it needs the explicit grant job.userns on this repo, which `*` does not carry: {}",
                    crate::requirements::USERNS_SANDBOXED_ASK, crate::requirements::GRANT_GIVEN_BY
                )));
            }
            req.extra.insert("userns".to_owned(), json!(true));
            crate::requirements::require(req, crate::requirements::USERNS_SANDBOXED_ASK)?;
        } else {
            req.extra.remove("userns");
        }
        if unsandboxed {
            req.extra.insert("unsandboxed".to_owned(), json!(true));
            crate::requirements::require(req, crate::requirements::OWN_ACCOUNT_ASK)?;
        }
        let asks_docker = params.get("docker").and_then(Value::as_bool).unwrap_or(false);
        let granted_docker = ctx.policy.holds_grant(store, actor, "job.docker", Some(&req.project), Some(&req.repo));
        if asks_docker && !granted_docker {
            return Err(FabError::forbidden(format!(
                "--docker hands the job the node's docker socket, so its containers run on the node: it needs the explicit grant job.docker on this repo, which `*` does not carry{}",
                PolicyEngine::grant_hint(store, actor, "job.docker", Some(&req.project), Some(&req.repo)),
            )));
        }
        let requires_ask = crate::node_runner::docker_requires_ask(
            crate::project_config::in_force(store.snapshot().projects.get(&req.project)).as_ref(),
        )?;
        // A job that fails for want of it is told to ask (engine/log_says.rs no_docker).
        let docker = if requires_ask { asks_docker } else { granted_docker };
        // An ask is a need of placement too: only a node the probe read docker on is a candidate. Docker the grant alone puts on
        // chooses among such nodes only where there is one (engine.rs requested_requirements).
        if asks_docker { crate::requirements::require(req, crate::requirements::DOCKER_ASK)?; }
        if docker && params.get("isolated_network").is_none() {
            req.extra.insert("docker".to_owned(), json!(true));
        }
        Ok(unsandboxed)
    }

    /// A submitter types its own key. One that names land work counts only for a principal that may land in this repo; anyone
    /// else's submit is marked, so its class comes from what it runs (engine.rs class_key). Where nobody may land, the right
    /// was never given out and its lack says nothing: the key counts as typed, and the job says that nothing judged it.
    fn judge_land_key(ctx: &RpcContext<'_>, store: &dyn FabStore, actor: &str, params: &Value, req: &mut SubmitRequest) {
        req.extra.remove(crate::engine::LAND_KEY_UNPROVEN);
        req.extra.remove(crate::engine::LAND_KEY_UNJUDGED);
        if !extract_idempotency_key("job.submit", params).is_some_and(|k| ctx.engine.key_names_land(k)) { return; }
        if !PolicyEngine::land_right_held(store, &req.project, &req.repo) {
            req.extra.insert(crate::engine::LAND_KEY_UNJUDGED.to_owned(), json!("no principal holds job.land or land.write in this repo, so its land key counts as typed"));
        } else if Self::authorize_any_cap(store, ctx.policy, actor, crate::policy::LAND_CAPS, Some(&req.project), Some(&req.repo)).is_err() {
            req.extra.insert(crate::engine::LAND_KEY_UNPROVEN.to_owned(), json!(true));
        }
    }

    /// Why a p0 does not count here, or None: the project names the seats whose p0 does (`fab.p0_seats`) and this job's
    /// (`serves.seat`) is not one. Land work, a land gate, the keeper's checks, a push proof and a release build keep theirs
    /// whoever sends them.
    fn p0_withheld(ctx: &RpcContext<'_>, store: &dyn FabStore, project: &str, land_priority: bool, extra: &BTreeMap<String, Value>, key: Option<&str>) -> Result<Option<String>, FabError> {
        let doc = crate::project_config::in_force(store.snapshot().projects.get(project));
        let seats = crate::project_config::p0_seats(doc.as_ref())?;
        let g = ctx.config.fleet_global_dir();
        let seat = extra.get("serves").and_then(|s| s.get("seat")).and_then(Value::as_str);
        if seats.is_empty() || seat.is_some_and(|s| seats.iter().any(|allowed| crate::seat_lineage::same_seat(g, s, allowed))) { return Ok(None); }
        let proven = !extra.contains_key(crate::engine::LAND_KEY_UNPROVEN);
        let own = crate::engine::land_gate_class(land_priority, extra).is_some()
            || key.is_some_and(|k| (proven && ctx.engine.key_names_land(k)) || k.starts_with(crate::engine::RELEASE_BUILD_KEY_PREFIX));
        if own { return Ok(None); }
        let who = seat.map_or_else(|| "this job names no seat".to_owned(), |s| format!("{s} is not one of them"));
        Ok(Some(format!("it runs as normal, not p0: this project takes p0 from the seats its fab.p0_seats names, and {who}")))
    }

    fn judge_p0(ctx: &RpcContext<'_>, store: &dyn FabStore, params: &Value, req: &mut SubmitRequest) -> Result<(), FabError> {
        req.extra.remove(crate::engine::P0_WITHHELD);
        if req.priority != "p0" || req.kind.as_deref() == Some("LAND") { return Ok(()); }
        if let Some(why) = Self::p0_withheld(ctx, store, &req.project, req.land_priority, &req.extra, extract_idempotency_key("job.submit", params))? {
            req.priority = crate::DEFAULT_JOB_PRIORITY.to_owned();
            req.extra.insert(crate::engine::P0_WITHHELD.to_owned(), json!(why));
        }
        Ok(())
    }

    /// `keyed` is the request's idempotency key and payload hash: the job's own commit keeps that key's receipt.
    fn op_job_submit(ctx: &RpcContext<'_>, actor: &str, params: &Value, keyed: Option<(String, String)>) -> Result<Value, FabError> {
        if params.get("preview").and_then(Value::as_bool) == Some(true) {
            return Self::op_job_preview(ctx, actor, params);
        }
        if ctx.admission_closed.load(Ordering::SeqCst) {
            return Err(Self::admission_closed_error(ctx, "job.submit"));
        }
        if params.get("kind").and_then(Value::as_str) == Some("LAND")
            && params.get("source").is_none()
            && params.get("isolated_network").is_none()
        {
            return Err(FabError::bad_request(GONE_LAND_MESSAGE));
        }
        let mut req = Self::parse_submit_request(params)?;
        if let Some(serves) = req.extra.remove("serves") {
            req.extra.insert("serves".to_owned(), crate::seat_lineage::normalize_from(ctx.config.fleet_global_dir(), serves));
        }
        req.keyed = keyed;
        crate::visit::route(ctx.config, &mut req)?;
        let is_land;
        let (sandbox, sandbox_net, exec_id, work_path, work_warn_pct, work_refuse_pct, unsandboxed) = {
            let guard = ctx.lock_store()?;
            ctx.policy.authorize(
                guard.as_ref(),
                actor,
                "job.submit",
                Some(&req.project),
                Some(&req.repo),
            )?;
            Self::judge_land_key(ctx, guard.as_ref(), actor, params, &mut req);
            // After authorize: a refused caller learns nothing of the project's suites.
            Self::take_suite(guard.as_ref(), &mut req, ctx.config.max_argv_items)?;
            Self::judge_p0(ctx, guard.as_ref(), params, &mut req)?;
            Self::refuse_unserved_step_plan(&req.command)?;
            // A drain's return canary passes that drain's fence (crate::node_drain), so only a node operator may name one.
            if req.extra.get(crate::node_drain::CANARY_KEY).is_some_and(|v| !v.is_null()) {
                ctx.policy.ensure_node_operator(guard.as_ref(), actor)?;
            }
            is_land = req.kind.as_deref() == Some("LAND");
            // A selected module's FAB_NEEDS are requirements, not grants. Read the verified
            // tree outside the store lock, then check the combined request before isolation.
            let guard = if !is_land && req.tip.is_some() && req.workdir.is_none()
                && !crate::test_options::argv_modules(&req.command).is_empty() {
                drop(guard);
                Self::bind_job_source(ctx, &mut req)?;
                let guard = ctx.lock_store()?;
                ctx.policy.authorize(guard.as_ref(), actor, "job.submit", Some(&req.project), Some(&req.repo))?;
                guard
            } else { guard };
            let unsandboxed =
                Self::resolve_and_authorize_sandbox_caps(ctx, guard.as_ref(), actor, &mut req, params)?;
            let snap = guard.snapshot();
            let s = snap
                .settings
                .get(fleetd_infra::settings_spec::fab::JOB_SANDBOX.key)
                .filter(|v| fleetd_infra::settings_spec::fab::JOB_SANDBOX.kind.admissible(v))
                .and_then(Value::as_str)
                .unwrap_or(&ctx.config.job_sandbox)
                .to_owned();
            let n = snap
                .settings
                .get(fleetd_infra::settings_spec::fab::JOB_SANDBOX_NETWORK.key)
                .filter(|v| fleetd_infra::settings_spec::fab::JOB_SANDBOX_NETWORK.kind.admissible(v))
                .and_then(Value::as_str)
                .unwrap_or(&ctx.config.job_sandbox_network)
                .to_owned();
            let wp = snap.settings.get("disk.work_path").and_then(Value::as_str).unwrap_or(&ctx.config.disk_work_path).to_owned();
            let ww = snap.settings.get("disk.work_warn_pct").and_then(Value::as_u64).unwrap_or(ctx.config.disk_work_warn_pct);
            let wr = snap.settings.get("disk.work_refuse_pct").and_then(Value::as_u64).unwrap_or(ctx.config.disk_work_refuse_pct);
            fn local_of(nd: &crate::store::NodeRecord) -> Option<&str> {
                nd.executor.as_deref().filter(|e| matches!(*e, "local" | "local-process"))
                    .or_else(|| (nd.executor.is_none() && nd.host == "local").then_some("local"))
            }
            let ex = req.extra.get("executor").and_then(Value::as_str).or_else(|| {
                req.pin_host.as_deref().and_then(|h| snap.nodes.get(h).and_then(local_of).or_else(|| (h == "local").then_some("local")))
                    .or_else(|| (!snap.nodes.is_empty() && snap.nodes.values().all(|nd| local_of(nd).is_some())).then(|| snap.nodes.values().find_map(local_of).unwrap_or("local")))
            }).map(str::to_owned);
            (s, n, ex, wp, ww, wr, unsandboxed)
        };
        ctx.storage.check_work_disk_cushion(&work_path, work_warn_pct, work_refuse_pct)?;
        let iso_net = match params.get("isolated_network") {
            None => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(FabError::bad_request("isolated_network asks only for none: a job may narrow its node's network, never widen it")),
        };
        let hub_ports: Vec<u16> = params.get("hub_ports").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok())).collect()).unwrap_or_default();
        if let Some((code, msg)) = crate::node_runner::isolation_refusal(
            &sandbox, &sandbox_net, iso_net, exec_id.as_deref(),
            unsandboxed,
            params.get("docker").and_then(Value::as_bool).unwrap_or(false),
            &hub_ports, is_land,
        ) {
            return Err(FabError::new(code, msg));
        }
        if !hub_ports.is_empty() && (sandbox_net != "shared" || is_land) {
            return Err(FabError::bad_request("hub ports require a direct node job with shared loopback networking"));
        }
        if is_land {
            return Err(FabError::bad_request(GONE_LAND_MESSAGE));
        }
        if req.command.is_empty() {
            return Err(FabError::bad_request("job command cannot be empty"));
        }
        if req.verified_tree.is_none() { Self::bind_job_source(ctx, &mut req)?; }
        // job.fabtest_trial (fabtest_trial.rs): a covered lane'd fab test is stamped for arm (a)'s hint, and on the
        // trial's ON side arm (b) may answer it with an earlier green job's instead of admitting a run.
        let trial_stamp = match crate::fabtest_trial::at_submit(ctx, actor, &mut req)? {
            crate::fabtest_trial::AtSubmit::Answer(answer) => return Ok(answer),
            crate::fabtest_trial::AtSubmit::Proceed(stamp) => stamp,
        };
        // Keep the hold through either engine call, which publishes the live job before returning.
        let _input_hold = req.extra.get("input").and_then(Value::as_str).filter(|d| !d.is_empty())
            .map(|input| ctx.sources.hold_input_for_submit(&req.project, input)).transpose()?;
        let project = req.project.clone();
        let mut answer = if req.extra.get("gate").and_then(|g| g.get("class")).and_then(Value::as_str) == Some("land-authority") {
            ctx.engine.submit_job_with_gate_auth(actor, req, &|store, project, repo| {
                ctx.policy.authorize(store, actor, "job.cancel", Some(project), Some(repo))
            })
        } else {
            ctx.engine.submit_job(actor, req)
        }?;
        if let Some(stamp) = &trial_stamp {
            crate::fabtest_trial::note_run(ctx.config, stamp, answer.get("job").and_then(Value::as_str).unwrap_or_default());
        }
        if let Some(note) = ctx.engine.tell_unread(&project, params)? {
            answer["ask_note"] = json!(match answer.get("ask_note").and_then(Value::as_str) { Some(waits) => format!("{waits}. {note}"), None => note });
        }
        Ok(answer)
    }

    fn bind_job_source(ctx: &RpcContext<'_>, req: &mut SubmitRequest) -> Result<(), FabError> {
        if req.workdir.is_none() {
            if let Some(ref tip) = req.tip {
                let bare = ctx.sources.bare_repo_dir(&req.project, &req.repo)?;
                if !bare.join("HEAD").exists() {
                    return Err(FabError::not_found(format!(
                        "source repository '{}/{}' is absent for requested tip '{tip}'",
                        req.project, req.repo
                    )));
                }
                let check = ctx.sources.source_check(
                    &req.project,
                    &req.repo,
                    tip,
                    ctx.config.pack_threads,
                    ctx.config.object_haves_max,
                    ctx.config.ancestor_haves_max,
                    &[],
                )?;
                let tree = check.get("tree").and_then(Value::as_str).ok_or_else(|| {
                    FabError::not_found(format!(
                        "requested tip '{tip}' is absent from source repository '{}/{}'",
                        req.project, req.repo
                    ))
                })?;
                if let Some(claimed) = req.tree.as_deref().filter(|t| !t.is_empty()) {
                    if claimed != tree {
                        return Err(FabError::bad_request(format!(
                            "tree '{claimed}' is not the tree of tip '{tip}' ({tree})"
                        )));
                    }
                }
                req.verified_tree = Some(tree.to_owned());
                // A symbolic or abbreviated revision cannot be persisted as a checkout pin.
                // Keep full tips; otherwise pin the exact tree the server just verified.
                if !fleetd_infra::crypto::is_full_oid(tip) {
                    req.tip = Some(tree.to_owned());
                }
                req.source_bare_dir = Some(bare);
                crate::requirements::include_module_needs(req, std::time::Duration::from_millis(ctx.config.probe_timeout_ms.max(5_000)))?;
            }
        }
        Ok(())
    }

    /// The request names `job_id`'s own project (DENIED when it names none or another) and `actor` holds `capability`
    /// in that project and the job's repo (NOT_FOUND when there is no such job). Some: the job lies past the store's
    /// load window, read from the store (policy `authorize_job`).
    fn authorize_job(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
        job_id: &str,
        capability: &str,
    ) -> Result<Option<crate::store::StoreSnapshot>, FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy
            .authorize_job(guard.as_ref(), actor, capability, job_id, request_project(params))
    }

    fn domain_admin(ctx: &RpcContext<'_>, actor: &str) -> Result<(), FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)
    }

    fn authorized_job_read(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<JobRecord, FabError> {
        let job_id = req_str_any(params, &["job", "job_id"])?;
        let not_found = || FabError::not_found(format!("job '{job_id}' not found"));
        match Self::authorize_job(ctx, actor, params, job_id, "job.read")? {
            Some(mut beyond) => beyond.jobs.remove(job_id).ok_or_else(not_found),
            None => ctx.lock_store()?.snapshot().jobs.get(job_id).cloned().ok_or_else(not_found),
        }
    }

    /// The job document of `job_id` from its `job_view`: of the snapshot, or of `beyond`, a read of a job past the load
    /// window (which takes the snapshot's nodes and settings, as the document names the executor from them).
    fn job_doc_of(engine: &JobEngine, view: &crate::store::StoreSnapshot, job_id: &str) -> Result<Value, FabError> {
        let job = view.jobs.get(job_id).ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        Ok(job_doc_with_snapshot(engine, job, view))
    }

    /// What `job_doc_of` reads of the store for one job, copied so the document is written with the store lock let go.
    fn job_view(snap: &crate::store::StoreSnapshot, beyond: Option<crate::store::StoreSnapshot>, job_id: &str) -> Result<crate::store::StoreSnapshot, FabError> {
        let mut view = match beyond {
            Some(beyond) => beyond,
            None => {
                let job = snap.jobs.get(job_id).ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
                let mut view = crate::store::StoreSnapshot::new("", 0, String::new());
                let current = job.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id));
                // The number a job last issued says whether it has other attempts: only then is every attempt looked at.
                match (job.attempt_seq(), current) {
                    (0, None) => {}
                    (1, Some(only)) => { view.attempts.insert(only.attempt_id.clone(), only.clone()); }
                    _ => for a in snap.attempts.values().filter(|a| a.job_id == job.job_id) { view.attempts.insert(a.attempt_id.clone(), a.clone()); },
                }
                view.jobs.insert(job_id.to_owned(), job.clone());
                view
            }
        };
        let hosts: BTreeSet<&str> = view.jobs.values().filter_map(|j| j.assigned_host.as_deref()).chain(view.attempts.values().map(|a| a.host.as_str())).collect();
        let nodes = hosts.into_iter().filter_map(|h| snap.nodes.get(h).map(|n| (h.to_owned(), n.clone()))).collect();
        view.nodes = nodes;
        view.settings = snap.settings.clone();
        Ok(view)
    }

    fn op_job_get(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let asked = req_str_any(params, &["job", "job_id"])?;
        let guard = ctx.lock_store()?;
        let read = |id: &str| ctx.policy.authorize_job(guard.as_ref(), actor, "job.read", id, request_project(params));
        // A cut id is the one job of the project that starts so. Only here: a client reads the whole id off this answer for its
        // log and its wait, and nothing that writes takes a cut one.
        let (job_id, beyond) = match (read(asked), request_project(params)) {
            (Err(e), Some(project)) if e.code == crate::ErrorCode::NotFound && crate::cut_job_id(asked).is_some_and(|n| n >= 12) => {
                match guard.jobs_starting(project, asked)?.as_slice() {
                    [] => return Err(e),
                    [one] => (one.clone(), read(one)?),
                    _ => return Err(FabError::not_found(format!("{}, and more than one job of the project starts so", e.message))),
                }
            }
            (beyond, _) => (asked.to_owned(), beyond?),
        };
        let job_id = job_id.as_str();
        let view = Self::job_view(guard.snapshot(), beyond, job_id)?;
        drop(guard);
        Ok(json!({ "job": Self::job_doc_of(ctx.engine, &view, job_id)? }))
    }

    fn op_job_wait(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job_id = req_str_any(params, &["job", "job_id"])?;
        // Only finished jobs lie past the load window: a wait on one answers at once, as on a loaded finished job.
        if let Some(beyond) = Self::authorize_job(ctx, actor, params, job_id, "job.read")? {
            let view = Self::job_view(ctx.lock_store()?.snapshot(), Some(beyond), job_id)?;
            return Ok(json!({ "job": Self::job_doc_of(ctx.engine, &view, job_id)? }));
        }
        let timeout_ms = params
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(ctx.config.job_wait_default_timeout_ms)
            .min(ctx.config.job_wait_max_ms);
        let seen = params.get("seen_revision").and_then(Value::as_u64);
        let job = ctx.engine.wait_job(job_id, seen, timeout_ms)?;
        // Post-job.wait `_credential_stands` check (blueprint section 2).
        let view = {
            let guard = ctx.lock_store()?;
            ctx.policy.ensure_credential_stands(guard.as_ref(), actor)?;
            let snap = guard.snapshot();
            // It may have ended and left the load window while this waited.
            let beyond = if snap.jobs.contains_key(&job.job_id) { None } else { guard.job_beyond_snapshot(&job.job_id)? };
            Self::job_view(snap, beyond, &job.job_id)?
        };
        Ok(json!({ "job": Self::job_doc_of(ctx.engine, &view, &job.job_id)? }))
    }

    fn op_job_list(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let live_only = match params.get("live") {
            Some(Value::Null) | None => match params.get("live_only") {
                Some(Value::Null) | None => false,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| FabError::bad_request("live must be boolean"))?,
            },
            Some(v) => v
                .as_bool()
                .ok_or_else(|| FabError::bad_request("live must be boolean"))?,
        };
        let own_fleet = match params.get("own_fleet") {
            Some(Value::Null) | None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| FabError::bad_request("own_fleet must be boolean"))?,
        };
        let project = match params.get("project") {
            Some(Value::Null) | None => None,
            Some(v) => v
                .as_str()
                .map(|s| (!s.is_empty()).then_some(s))
                .ok_or_else(|| FabError::bad_request("project must be a string"))?,
        };
        let repo = match params.get("repo") {
            Some(Value::Null) | None => None,
            Some(v) => v
                .as_str()
                .map(|s| (!s.is_empty()).then_some(s))
                .ok_or_else(|| FabError::bad_request("repo must be a string"))?,
        };
        let kind = match params.get("kind") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let k = v
                    .as_str()
                    .filter(|s| matches!(*s, "TEST" | "BUILD" | "LAND"))
                    .ok_or_else(|| FabError::bad_request("kind must be TEST, BUILD or LAND"))?;
                Some(k)
            }
        };
        let (state_filter, state_filter_str) = match params.get("state") {
            Some(Value::Null) | None => (None, None),
            Some(v) => {
                let raw = v
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("state must be a non-empty string"))?;
                let upper = raw.to_ascii_uppercase();
                let parsed: JobState = serde_json::from_value(Value::String(upper.clone()))
                    .map_err(|_| FabError::bad_request(format!("invalid job state '{raw}'")))?;
                (Some(parsed), Some(upper))
            }
        };
        let failure_class_filter = match params.get("failure_class") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let raw = v
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("failure_class must be 'infra' or 'test'"))?;
                let parsed = FailureClass::parse(raw)
                    .ok_or_else(|| FabError::bad_request(format!("invalid failure_class '{raw}': expected 'infra' or 'test'")))?;
                Some(parsed)
            }
        };
        let submitted_by = match params.get("submitted_by") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("submitted_by must be a non-empty string"))?;
                Some(s)
            }
        };
        let tree_filter = match params.get("tree") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let raw = v
                    .as_str()
                    .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| {
                        FabError::bad_request("tree must be a 40-character ASCII hex string")
                    })?;
                Some(raw.to_ascii_lowercase())
            }
        };
        let lane_filter = match params.get("lane") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let raw = v
                    .as_str()
                    .map(str::trim)
                    .map(strip_lane_suffix)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("lane must be a non-empty string"))?;
                Some(raw.to_owned())
            }
        };
        let seat_filter = match params.get("seat") {
            Some(Value::Null) | None => None,
            Some(v) => {
                let raw = v
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("seat must be a non-empty string"))?;
                Some(raw.to_owned())
            }
        };
        let compact = match params.get("compact") {
            Some(Value::Null) | None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| FabError::bad_request("compact must be boolean"))?,
        };
        let before = match params.get("before") {
            Some(Value::Null) | None => None,
            Some(v) => match v.as_i64() {
                Some(n) if n > 0 => Some(n),
                _ => {
                    return Err(FabError::bad_request(
                        "before must be a positive signed 64-bit row cursor",
                    ))
                }
            },
        };
        let wanted_limit = match params.get("limit") {
            Some(Value::Null) | None => None,
            Some(v) => match v.as_u64() {
                Some(n) if n > 0 => Some(usize::try_from(n).unwrap_or(usize::MAX)),
                _ => return Err(FabError::bad_request("limit must be a positive integer")),
            },
        };

        let since = match params.get("since") {
            Some(Value::Null) | None => None,
            Some(v) => Some(v.as_i64().filter(|s| *s >= 0).ok_or_else(|| FabError::bad_request("since must be unix seconds"))?),
        };
        let after = match params.get("after") {
            Some(Value::Null) | None => None,
            Some(v) => match (v.get(0).and_then(Value::as_i64), v.get(1).and_then(Value::as_str)) {
                (Some(stamp), Some(id)) if since.is_some() => Some((stamp, id.to_owned())),
                _ => return Err(FabError::bad_request("after is the [stamp, job_id] of a since page's next_after")),
            },
        };
        let spec_filters = SpecFilters { kind, failure_class: failure_class_filter, tree: tree_filter.as_deref(), lane: lane_filter.as_deref(), seat: seat_filter.as_deref() };

        let guard = ctx.lock_store()?;
        let snap = guard.snapshot();
        if let Some(proj) = project {
            if ctx
                .policy
                .granted_repos(guard.as_ref(), actor, "job.read", proj)
                .is_empty()
            {
                // The same words a missing right gets everywhere else (policy.rs authorize): the actor label, then the
                // `fabd admin grant.add` call and who gives it, so a refused list says its way on. Nothing is granted.
                let label = PolicyEngine::actor_label(guard.as_ref(), actor);
                let hint = PolicyEngine::grant_hint(guard.as_ref(), actor, "job.read", Some(proj), None);
                let mut said = format!("principal {label} lacks 'job.read' on any repo in project '{proj}'");
                // Name the project's repos when there are few, so the caller sees what job.read would open.
                let mut repos: Vec<&str> = snap
                    .repos
                    .values()
                    .filter(|r| r.project == proj)
                    .map(|r| r.name.as_str())
                    .collect();
                if !repos.is_empty() && repos.len() <= 5 {
                    repos.sort_unstable();
                    said.push_str(&format!(" (its repos: {})", repos.join(", ")));
                }
                return Err(FabError::forbidden(format!("{said}{hint}")));
            }
            if let Some(r) = repo {
                ctx.policy
                    .authorize(guard.as_ref(), actor, "job.read", Some(proj), Some(r))?;
            }
        }
        let default_scope = project.is_none().then(|| actor.to_owned());
        let caller_fleet = if own_fleet {
            let p = snap.principals.get(actor).ok_or_else(|| {
                FabError::forbidden("a fleet filter needs an authenticated fleet identity")
            })?;
            let f = p
                .extra
                .get("fleet")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.config.domain_id);
            if f.is_empty() {
                return Err(FabError::forbidden(
                    "a fleet filter needs an authenticated fleet identity",
                ));
            }
            Some(f.to_owned())
        } else {
            None
        };

        let page_cap = snap
            .settings
            .get(fleetd_infra::settings_spec::fab::READ_PAGE_ROWS.key)
            .filter(|v| fleetd_infra::settings_spec::fab::READ_PAGE_ROWS.kind.admissible(v))
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or_else(|| {
                fleetd_infra::settings_spec::fab::READ_PAGE_ROWS
                    .kind
                    .default_json()
                    .as_u64()
                    .unwrap_or(200) as usize
            });
        let effective_limit = wanted_limit.unwrap_or(page_cap).min(page_cap);
        if let Some(since) = since {
            let Some(project) = project else { return Err(FabError::bad_request("since reads the finished jobs of one project: name it")) };
            if live_only || own_fleet || before.is_some() || submitted_by.is_some() {
                return Err(FabError::bad_request("since reads finished jobs: it takes no live, before, submitted_by or own_fleet"));
            }
            if state_filter.is_some_and(|st| !st.is_terminal()) {
                return Err(FabError::bad_request("since reads finished jobs: state is SUCCEEDED, FAILED or CANCELLED"));
            }
            let Some((db, root)) = guard.finished_db() else { return Err(FabError::internal("this store keeps no finished_jobs rows")) };
            drop(guard);
            let ask = crate::finished_read::Ask { project, repo, state: state_filter_str, since, after };
            return Self::finished_page(ctx, actor, &db, &root, &ask, &spec_filters, effective_limit, page_cap);
        }

        // Assign stable, strictly monotonic 1-based row cursors in ascending (created_ms, job_id)
        // order so newest-first sorting matches rid DESC and `before` / `next_before` pagination
        // never drops or duplicates jobs sharing the same millisecond.
        let mut ordered: Vec<&JobRecord> = snap.jobs.values().collect();
        ordered.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then_with(|| a.job_id.cmp(&b.job_id)));
        let default_fleet = ctx.config.domain_id.as_str();
        let mut more = false;
        let mut matched: Vec<(i64, JobRecord, String)> = Vec::new();
        for (idx, j) in ordered.into_iter().enumerate().rev() {
            let rid = i64::try_from(idx).unwrap_or(i64::MAX - 1).saturating_add(1);
            if before.is_some_and(|cursor| rid >= cursor) {
                continue;
            }
            if live_only && !j.state.is_live() {
                continue;
            }
            if project.is_some_and(|p| j.project != p) {
                continue;
            }
            if repo.is_some_and(|r| j.repo != r) {
                continue;
            }
            if state_filter.is_some_and(|st| j.state != st) || !spec_filters.matches(ctx, j) {
                continue;
            }
            let formatted_submitter = job_list_submitted_by(snap, default_fleet, &j.submitted_by);
            // The caller's own jobs by default; `submitted_by` still asks for a named submitter within them.
            if let Some(me) = default_scope.as_deref() {
                if j.submitted_by != me {
                    continue;
                }
            }
            if submitted_by.is_some_and(|want_sb| {
                !job_matches_submitted_by(snap, default_fleet, j, &formatted_submitter, want_sb)
            }) {
                continue;
            }
            if caller_fleet.as_deref().is_some_and(|want_fleet| {
                job_fleet_of(snap, default_fleet, &j.submitted_by).as_deref() != Some(want_fleet)
            }) {
                continue;
            }
            if !ctx.policy.holds_grant(
                guard.as_ref(),
                actor,
                "job.read",
                Some(&j.project),
                Some(&j.repo),
            ) {
                continue;
            }
            // One match past the page says there is more; its record is not needed.
            if matched.len() == effective_limit {
                more = true;
                break;
            }
            matched.push((rid, j.clone(), formatted_submitter));
        }
        let mut written: BTreeMap<String, Value> = matched
            .iter()
            .map(|(_, j, _)| (j.job_id.clone(), job_written_bytes(snap, j)))
            .collect();
        let held_since = snap.finished_held_since_ms;
        drop(guard);

        let mut filters = serde_json::Map::new();
        filters.insert("own_fleet".to_owned(), json!(own_fleet));
        filters.insert("live".to_owned(), json!(live_only));
        // A listing scoped to its caller says so, so a reader of the reply knows the page holds only its own jobs.
        if default_scope.is_some() {
            filters.insert("submitted_by".to_owned(), json!(actor));
        }
        if let Some(sb) = submitted_by {
            filters.insert("submitted_by".to_owned(), json!(sb));
        }
        if let Some(k) = kind {
            filters.insert("kind".to_owned(), json!(k));
        }
        if let Some(r) = repo {
            filters.insert("repo".to_owned(), json!(r));
        }
        if let Some(ref st) = state_filter_str {
            filters.insert("state".to_owned(), json!(st));
        }
        if let Some(fc) = failure_class_filter {
            filters.insert("failure_class".to_owned(), json!(fc.as_str()));
        }
        if let Some(p) = project {
            filters.insert("project".to_owned(), json!(p));
        }
        if let Some(ref t) = tree_filter {
            filters.insert("tree".to_owned(), json!(t));
        }
        if let Some(ref l) = lane_filter {
            filters.insert("lane".to_owned(), json!(l));
        }
        if let Some(ref s) = seat_filter {
            filters.insert("seat".to_owned(), json!(s));
        }
        if compact {
            filters.insert("compact".to_owned(), json!(true));
        }

        let envelope = serde_json::to_vec(&json!({
            "ok": true, "jobs": [], "filters": Value::Object(filters.clone()), "next_before": i64::MAX,
        }))
        .map_or(0, |v| v.len());
        let budget = ctx.config.max_frame_bytes.saturating_sub(envelope);
        let mut jobs: Vec<Value> = Vec::new();
        let mut used = 0usize;
        let mut last_rid = None;
        for (rid, j, formatted_submitter) in matched {
            let mut doc = if compact { compact_job_doc(&j) } else { job_doc(&j) };
            if let Some(obj) = doc.as_object_mut() {
                obj.insert("rid".to_owned(), json!(rid));
                obj.insert("submitted_by".to_owned(), json!(formatted_submitter));
                obj.insert(WRITTEN_BYTES_KEY.to_owned(), written.remove(&j.job_id).unwrap_or(Value::Null));
            }
            let size = serde_json::to_vec(&doc).map_or(usize::MAX, |v| v.len()).saturating_add(usize::from(!jobs.is_empty()));
            if used.saturating_add(size) > budget {
                if jobs.is_empty() {
                    return Err(FabError::new(
                        crate::ErrorCode::TooLarge,
                        format!(
                            "job {} alone is {size} bytes, past the {}-byte reply frame, so job.list cannot carry it; read it with job.get",
                            j.job_id, ctx.config.max_frame_bytes
                        ),
                    ));
                }
                more = true;
                break;
            }
            used += size;
            jobs.push(doc);
            last_rid = Some(rid);
        }
        let next_before = if more { last_rid } else { None };

        let mut reply = json!({
            "jobs": jobs,
            "filters": Value::Object(filters),
            "next_before": next_before,
        });
        if let Some(held) = held_since.filter(|_| next_before.is_none() && !live_only) {
            reply[crate::queue_waits::HELD_SINCE_KEY] = json!(held as f64 / 1000.0);
            reply[crate::queue_waits::HELD_WHERE_KEY] = json!(crate::sqlite_store::FABD_DB_FILE_NAME);
        }
        Ok(reply)
    }

    #[allow(clippy::too_many_arguments)]
    fn finished_page(
        ctx: &RpcContext<'_>,
        actor: &str,
        db: &std::path::Path,
        root: &std::path::Path,
        ask: &crate::finished_read::Ask<'_>,
        spec_filters: &SpecFilters<'_>,
        limit: usize,
        page_cap: usize,
    ) -> Result<Value, FabError> {
        let until = crate::now_ms() / 1000;
        let may_read = |repos: &mut std::collections::BTreeSet<String>| {
            let guard = ctx.lock_store()?;
            repos.retain(|repo| ctx.policy.holds_grant(guard.as_ref(), actor, "job.read", Some(ask.project), Some(repo)));
            Ok(())
        };
        let budget = ctx.config.max_frame_bytes.saturating_sub(4096);
        let (mut jobs, mut used, mut read, mut last) = (Vec::new(), 0usize, 0usize, None);
        let more = crate::finished_read::walk(db, root, ask, may_read, |stamp, job| {
            if read == page_cap.saturating_mul(20) {
                return Ok(false);
            }
            if spec_filters.matches(ctx, &job) {
                if jobs.len() == limit {
                    return Ok(false);
                }
                let mut doc = compact_job_doc(&job);
                doc["assigned_host"] = json!(job.assigned_host);
                used += serde_json::to_vec(&doc)?.len() + 1;
                if used > budget {
                    if jobs.is_empty() {
                        return Err(FabError::new(crate::ErrorCode::TooLarge, format!("job {} alone passes the reply frame; read it with job.get", job.job_id)));
                    }
                    return Ok(false);
                }
                jobs.push(doc);
            }
            read += 1;
            last = Some((stamp, job.job_id));
            Ok(true)
        })?;
        Ok(json!({ "jobs": jobs, "since": ask.since, "until": until, "next_after": last.filter(|_| more),
            "filters": { "project": ask.project, "repo": ask.repo, "state": ask.state, "kind": spec_filters.kind, "tree": spec_filters.tree,
                "lane": spec_filters.lane, "seat": spec_filters.seat, "failure_class": spec_filters.failure_class.map(FailureClass::as_str) } }))
    }

    fn op_job_log(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job = Self::authorized_job_read(ctx, actor, params)?;
        let job_id = &job.job_id;
        let want_node = params.get("node").and_then(Value::as_bool) == Some(true);
        // A result that is kept and names no log is a run with none: an empty page. A removed one takes its end time with it.
        let none_recorded = job.finished_ms.is_some() && job.log_path.as_deref().is_none_or(str::is_empty) && job.current_attempt_id.is_none();
        let ended_ms = (!none_recorded && matches!(job.state, JobState::Succeeded | JobState::Failed | JobState::Cancelled)).then(|| job.finished_ms.unwrap_or(job.updated_ms));
        // An older record names a finished log by its content hash; those bytes lie in a store this daemon does not read.
        let kept_by_hash = job.log_path.clone().filter(|r| r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit()));
        let (attempt, path) = match params.get("attempt").and_then(Value::as_str) {
            Some(asked) => (Some(asked.to_owned()), Some(crate::job_log::of_attempt(ctx.config, &job, asked)?)),
            None => crate::job_log::source(ctx.config, &job),
        };
        // Plain or packed; the path answered is the file that holds it.
        let mut held_log = path.map(|p| fleetd_infra::joblog::open(&p)).transpose()?.flatten();
        let existing_path = held_log.as_ref().map(|log| log.path.to_string_lossy().into_owned());
        if existing_path.is_none() && want_node {
            if let Some(host) = job
                .assigned_host
                .as_deref()
                .filter(|h| !h.is_empty() && *h != crate::sqlite_store::UNPLACED_NODE)
            {
                let effect_key = job
                    .extra
                    .get("prior_effect_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let is_remote = ctx.engine.is_remote_host(host)
                    || (!matches!(host, "local" | "local-process") && effect_key.is_some());
                if is_remote {
                    let mut keys: Vec<&str> = Vec::new();
                    if let Some(att) = job.current_attempt_id.as_deref().filter(|s| !s.is_empty()) {
                        keys.push(att);
                    }
                    if let Some(ek) = effect_key {
                        if !keys.contains(&ek) {
                            keys.push(ek);
                        }
                    }
                    let page_cap = if ctx.config.log_page_bytes == 0 {
                        crate::DEFAULT_LOG_PAGE_BYTES
                    } else {
                        ctx.config.log_page_bytes
                    }
                    .min(ctx.config.max_raw_stream_bytes);
                    let req_offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0);
                    let req_limit = params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map_or(page_cap, |n| usize::try_from(n).unwrap_or(usize::MAX))
                        .min(page_cap);
                    for key in keys {
                        if let Some(slice) = ctx.engine.read_remote_log(host, key, req_offset, req_limit)? {
                            let total = slice.total_size;
                            let start = slice.offset;
                            let end = start.saturating_add(slice.bytes.len() as u64);
                            return Ok(json!({
                                "job_id": job_id,
                                "log": String::from_utf8_lossy(&slice.bytes),
                                "text": base64_encode(&slice.bytes),
                                "offset": start,
                                "next": end,
                                "eof": end >= total,
                                "total": total,
                                "stored": total,
                                "size": total,
                                "log_path": Value::Null,
                            }));
                        }
                    }
                }
            }
        }
        if let Some(hash) = kept_by_hash.filter(|_| existing_path.is_none()) {
            let when = ended_ms.map_or_else(|| "UNKNOWN".to_owned(), utc_second);
            let live = crate::live_setting(&ctx.lock_store()?.snapshot().settings, ctx.config, crate::retention::RESULT_RETENTION_MIN)
                .and_then(Value::as_u64);
            let (keep_min, rule) = match live {
                Some(0) => (
                    None,
                    "job.result_retention_min is 0, so this daemon's own retention never lets a result go: the bytes left before this store read them".to_owned(),
                ),
                Some(keep) => (
                    Some(keep),
                    format!("job.result_retention_min is {keep} min, so a finished job's result goes {keep} min after it ended"),
                ),
                None => (
                    Some(crate::retention::DEFAULT_RESULT_RETENTION_MIN),
                    format!("job.result_retention_min is unset, so the default {} min stands", crate::retention::DEFAULT_RESULT_RETENTION_MIN),
                ),
            };
            let since = match (ended_ms, keep_min) {
                (Some(ms), Some(keep)) => format!(", its bytes have been gone since {} at the earliest", utc_second(ms.saturating_add(keep.saturating_mul(60_000)))),
                (_, None) => String::new(),
                (None, Some(_)) => ", its bytes have been gone since UNKNOWN".to_owned(),
            };
            return Err(FabError::not_found(format!(
                "job {job_id}'s log is recorded by hash, content not here (sha256 {hash}); it ended {when}{since}; the rule: {rule}")));
        }
        if existing_path.is_none() {
            // An empty log would read as a run that said nothing.
            let expired = |t| ctx.lock_store().map(|store| crate::retention::result_expired(&store.snapshot().settings, ctx.config, t));
            if let Some(keep) = ended_ms.map(expired).transpose()?.flatten() {
                return Err(FabError::not_found(format!("no log of job {job_id} is kept: a finished job's result goes after {keep} min (job.result_retention_min)")));
            }
        }
        // A page by offset reads its page alone; the last `lines` of a log are found in the whole of it.
        let mut whole = Vec::new();
        if params.get("lines").and_then(Value::as_u64).is_some() {
            if let Some(log) = &mut held_log { std::io::Read::read_to_end(log, &mut whole)?; }
        }
        let total = if whole.is_empty() { held_log.as_ref().map_or(0, |log| log.len() as usize) } else { whole.len() };
        let (start, end) = if let Some(want) = params.get("lines").and_then(Value::as_u64).map(|n| n as usize) {
            let bytes = &whole;
            let mut seen = 0usize;
            let s = if want == 0 || bytes.is_empty() { total } else {
                bytes.iter().enumerate().rev().find_map(|(i, &b)| (b == b'\n' && i + 1 < total && { seen += 1; seen == want }).then_some(i + 1)).unwrap_or(0)
            };
            (s, total)
        } else {
            let s = (params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize).min(total);
            let lim = params.get("limit").and_then(Value::as_u64).map(|n| n as usize).unwrap_or(ctx.config.log_page_bytes).min(ctx.config.log_page_bytes);
            (s, s.saturating_add(lim).min(total))
        };
        let bytes = if params.get("lines").and_then(Value::as_u64).is_some() { whole[start..end].to_vec() } else {
            let mut page = Vec::new();
            if let Some(log) = &mut held_log {
                std::io::Seek::seek(log, std::io::SeekFrom::Start(start as u64))?;
                std::io::Read::read_to_end(&mut std::io::Read::take(log, (end - start) as u64), &mut page)?;
            }
            page
        };
        let mut resp = json!({
            "job_id": job_id, "log": String::from_utf8_lossy(&bytes), "text": base64_encode(&bytes),
            "offset": start, "next": end, "eof": end >= total, "total": total, "stored": total, "log_path": existing_path,
            "earlier_attempts": crate::job_log::earlier(ctx.config, &job, attempt.as_deref()), "attempt": attempt,
        });
        if want_node && existing_path.is_some() { resp["size"] = json!(total); }
        Ok(resp)
    }

    fn validate_cancel(ctx: &RpcContext<'_>, params: &Value) -> Result<(), FabError> {
        let by = &params["by"];
        if !by.is_null() {
            if !by.as_object().is_some_and(|m| m.keys().all(|k| matches!(k.as_str(), "seat" | "session"))) {
                return Err(FabError::new(crate::ErrorCode::Invalid, "by must be an object of {seat, session}"));
            }
            serves_spec(by).map_err(|e| FabError::new(crate::ErrorCode::Invalid, e.message.replace("serves", "by")))?;
        }
        let limit = ctx.config.extra.get("job.cancel_reason_max_chars").and_then(Value::as_u64).unwrap_or(300);
        if let Some(r) = params.get("reason").filter(|r| !r.is_null()) {
            r.as_str().filter(|s| !s.trim().is_empty() && s.chars().count() as u64 <= limit
                && !s.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')))
                .ok_or_else(|| FabError::new(crate::ErrorCode::Invalid, format!("reason must be one printable line of 1 to {limit} characters")))?;
        }
        Ok(())
    }

    /// Whose job `seat` is about to cancel or resize, as words that name it; None where it is the seat's own. A seat's
    /// own job carries its name. One that names no seat came from a script, a timer or another project's run, and is
    /// not this seat's either. The release follower's build names no seat too, so its key says what it is.
    fn whose_job(store: &dyn FabStore, config: &crate::FabConfig, target: &JobRecord, by: &Value, seat: &str) -> Option<String> {
        let serves = |k: &str| target.extra.get("serves").and_then(|s| s[k].as_str());
        let owner = serves("seat");
        if owner.is_some_and(|o| crate::seat_lineage::same_seat(config.fleet_global_dir(), o, seat))
            || owner.is_none() && serves("session").is_some_and(|s| by["session"].as_str() == Some(s))
        { return None; }
        let sent = || job_list_submitted_by(store.snapshot(), &config.domain_id, &target.submitted_by);
        let built = target.extra.get("idempotency_key").and_then(Value::as_str)
            .and_then(|key| key.strip_prefix(crate::engine::RELEASE_BUILD_KEY_PREFIX))
            .and_then(|rest| rest.get(..12));
        let whose = match (built, owner) {
            (Some(sha), _) => format!("is the release build: it builds the version that goes live, {sha} (sent by {})", sent()),
            (None, Some(owner)) => format!("serves seat {owner}"),
            (None, None) => format!("names no seat (sent by {})", sent()),
        };
        let project = store.snapshot().projects.get(&target.project).map_or(target.project.as_str(), |p| p.name.as_str());
        Some(format!("job {} of project {project} {whose}", target.job_id))
    }

    fn op_job_cancel(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job_id = req_str_any(params, &["job", "job_id"])?;
        let by = &params["by"];
        let reason = params["reason"].as_str();
        let require_reason = ctx.config.extra.get("job.cancel_foreign_needs_reason").and_then(Value::as_bool).unwrap_or(true);
        let key = extract_idempotency_key("job.cancel", params);
        let guard = ctx.lock_store()?;
        let beyond = ctx.policy.authorize_job(guard.as_ref(), actor, "job.cancel", job_id, request_project(params))?;
        let target = beyond.as_ref().unwrap_or(guard.snapshot()).jobs.get(job_id)
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        let whose = by["seat"].as_str().and_then(|seat| Some((seat, Self::whose_job(guard.as_ref(), ctx.config, target, by, seat)?)));
        if let (Some((seat, whose)), true, None) = (&whose, require_reason, reason) {
            return Err(FabError::new(crate::ErrorCode::CancelReasonRequired, format!(
                "{whose}, not {seat}: a cancel of another's job says why (`fab job cancel {job_id} --reason TEXT`)")));
        }
        let retry = target.state == JobState::CancelRequested;
        let ended = target.state.is_terminal().then(|| {
            let exit = target.exit_code.filter(|c| *c >= 0).map(|c| format!(", exit {c}")).unwrap_or_default();
            format!("job {job_id} had already ended: {}{exit}; nothing was cancelled", json!(target.state).as_str().unwrap_or("ended"))
        });
        let who = job_list_submitted_by(guard.snapshot(), &ctx.config.domain_id, actor);
        let whose = whose.map(|(_, whose)| whose);
        drop(guard);
        let record = |target: &JobRecord| {
            if target.state == JobState::CancelRequested { return (None, None); }
            let action = if target.state == JobState::Accepted { "cancelled before dispatch" } else { "cancel requested" };
            let caller = ["seat", "session"].into_iter().filter_map(|k| by[k].as_str().map(|s| format!("{k} {s}")))
                .collect::<Vec<_>>().join(" ");
            let caller = if caller.is_empty() { "no seat named" } else { &caller };
            let said = format!("{action} by {who}, {caller} (cancel key {}): {}", key.unwrap_or("unknown"), reason.unwrap_or("no reason given"));
            let request = key.map(|key| {
                let mut detail = json!({"job_id": job_id, "was": target.state});
                if !by.is_null() { detail["by"] = by.clone(); }
                if let Some(why) = reason { detail["reason"] = json!(why); }
                json!({"actor": actor, "key": key, "generation": params["generation"], "detail": detail})
            });
            (Some(said), request)
        };
        // A remote stop can need another try. Retry the stop, never replace its first sender.
        let job = if retry { ctx.engine.cancel_job(job_id)? } else { ctx.engine.cancel_job_recording(job_id, record)? };
        let mut reply = json!({"job": job_doc(&job), "state": job.state, "replayed": false});
        if job.state == JobState::CancelRequested {
            if let Some(note) = job.extra.get("cancel_pending") { reply["cancel_pending"] = note.clone(); }
        }
        // The client prints this line for its bare state: `FAILED` alone read as a cancel that failed.
        if let Some(said) = ended { reply["unchanged"] = json!(said); }
        // A cancel that gave its reason at once was never refused: it is told whose job it was all the same.
        if let Some(whose) = whose { reply["whose"] = json!(whose); }
        if let Some(c) = job.extra.get("cancel_request").filter(|c| c["actor"] == actor && c["key"].as_str() == key) {
            reply["receipt"] = c["receipt"].clone();
        }
        Ok(reply)
    }

    fn op_job_resize(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job_id = req_str_any(params, &["job", "job_id"])?;
        let by = &params["by"];
        let reason = params["reason"].as_str();
        let require_reason = ctx.config.extra.get("job.cancel_foreign_needs_reason").and_then(Value::as_bool).unwrap_or(true);
        let guard = ctx.lock_store()?;
        let beyond = ctx.policy.authorize_job(guard.as_ref(), actor, "job.cancel", job_id, request_project(params))?;
        let target = beyond.as_ref().unwrap_or(guard.snapshot()).jobs.get(job_id)
            .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
        if let (Some(seat), true, None) = (by["seat"].as_str(), require_reason, reason) {
            if let Some(whose) = Self::whose_job(guard.as_ref(), ctx.config, target, by, seat) {
                return Err(FabError::new(crate::ErrorCode::CancelReasonRequired, format!(
                    "{whose}, not {seat}: a resize of another's job says why (`fab job resize {job_id} --reason TEXT`)")));
            }
        }
        drop(guard);
        let positive = |key: &str| params.get(key).map(|v| {
            v.as_u64().filter(|&n| n > 0).ok_or_else(|| FabError::bad_request(format!("{key} must be a positive integer")))
        }).transpose();
        let wall = positive("wall_ms")?;
        let cores = positive("cores")?.map(|n| u32::try_from(n).map_err(|_| FabError::bad_request("cores out of range"))).transpose()?;
        let (job, wall_said) = match (cores, wall) {
            (Some(n), None) => (ctx.engine.resize_job(job_id, n, actor)?, None),
            (_, Some(_)) => ctx.engine.resize_limits(job_id, cores, wall, actor)?,
            (None, None) => return Err(FabError::bad_request("name cores, wall_ms or both")),
        };
        let mut reply = json!({"job": job_doc(&job)});
        let mut lines = Vec::new();
        if cores.is_some() {
            let queued = job.waits_unplaced();
            reply["cores"] = json!(if queued { job.max_cores } else { job.allocated_cores });
            lines.push(if queued { format!("{job_id} is queued: it now asks for {} cores, at least {}", job.max_cores, job.min_cores) }
                else { format!("resized {job_id} to {} cores; it stays there: fab no longer grows or shrinks a job resized by hand", job.allocated_cores) });
        }
        if let Some(said) = wall_said {
            reply["wall_ms"] = json!(wall);
            lines.push(said);
        }
        reply["said"] = json!(lines.join("\n"));
        Ok(reply)
    }

    /// The right a submit at this class needs moves a waiting job to it (job.submit), for the job's own sender alone.
    fn op_job_priority(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job_id = req_str_any(params, &["job", "job_id"])?;
        Self::authorize_job(ctx, actor, params, job_id, "job.submit")?;
        let priority = crate::priority_class(req_str(params, "priority")?).map_err(|why| FabError::new(crate::ErrorCode::Invalid, why))?;
        if priority == "p0" {
            let guard = ctx.lock_store()?;
            let job = guard.snapshot().jobs.get(job_id).ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
            let key = job.extra.get("idempotency_key").and_then(Value::as_str);
            if let Some(why) = Self::p0_withheld(ctx, guard.as_ref(), &job.project, job.land_priority, &job.extra, key)? {
                return Err(FabError::forbidden(format!("{job_id} stays {}: {why}", job.priority)));
            }
        }
        let (job, said) = ctx.engine.set_priority(job_id, &priority, actor)?;
        Ok(json!({"job": job_doc(&job), "priority": job.priority, "said": said}))
    }

    /// How long ago a millisecond stamp fell, in the largest whole unit under a day: `37s`, `4m`, `2h`, `3d`.
    fn span(ago_ms: u64) -> String {
        if ago_ms < 60_000 { format!("{}s", ago_ms / 1000) }
        else if ago_ms < 3_600_000 { format!("{}m", ago_ms / 60_000) }
        else if ago_ms < 86_400_000 { format!("{}h", ago_ms / 3_600_000) }
        else { format!("{}d", ago_ms / 86_400_000) }
    }

    fn op_job_top(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job = Self::authorized_job_read(ctx, actor, params)?;
        let host = job.assigned_host.as_deref().unwrap_or("-");
        let state_str = serde_json::to_value(job.state).ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", job.state));
        let reading = ctx.engine.busy_of(&job.job_id).map(|b| (b * 100.0).round() / 100.0);
        let text = if job.state.is_terminal() {
            let when = match job.finished_ms {
                Some(ms) => format!("{} ({} ago)", crate::engine::booking_notice::said(ms / 1000), Self::span(now_ms().saturating_sub(ms))),
                None => "at an unknown time".to_owned(),
            };
            let used = reading.map_or_else(|| "no reading left".to_owned(), |b| format!("last reading: cores_used={b:.2}"));
            format!("job {} ({state_str}) node={host} ended {when}, {used} allocated={}\n", job.job_id, job.allocated_cores)
        } else {
            format!(
                "job {} ({state_str}) node={host} cores_used={:.2} allocated={}\n",
                job.job_id, reading.unwrap_or(0.0), job.allocated_cores
            )
        };
        let mut text = text;
        let mut top = json!({
            "job_id": job.job_id, "state": job.state, "host": job.assigned_host, "node": job.assigned_host,
            "allocated_cores": job.allocated_cores, "grant": job.allocated_cores, "cores_used": reading.unwrap_or(0.0),
            "ended_ms": job.finished_ms,
        });
        // A running job's processes, over one sample on its node (crate::job_top); one with none to read says why.
        if let Some(attempt) = job.current_attempt_id.as_deref().filter(|_| job.state == JobState::Running) {
            match ctx.engine.attempt_top(attempt, crate::job_top::SAMPLE_S) {
                Ok(Some(mut read)) => {
                    text += &crate::job_top::text(&format!("{} on {host}", job.job_id), &read);
                    if read["cores_used"].is_null() { read["cores_used"] = top["cores_used"].clone(); }
                    if let (Some(top), Value::Object(read)) = (top.as_object_mut(), read) { top.extend(read); }
                }
                unread => {
                    let why = unread.err().map_or_else(|| "its executor keeps no cgroup of it".to_owned(), |e| e.message);
                    text += &format!("its processes were not read: {why}\n");
                    top["unread"] = json!(why);
                }
            }
        }
        Ok(json!({
            "ok": true, "job_id": job.job_id, "state": job.state, "host": job.assigned_host,
            "allocated_cores": job.allocated_cores, "min_cores": job.min_cores, "max_cores": job.max_cores,
            "top": top, "text": text,
        }))
    }

    fn op_job_artifacts(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job = Self::authorized_job_read(ctx, actor, params)?;
        let mut out = json!({ "job_id": job.job_id, "artifacts": job.artifacts });
        if let Some(file) = params.get("file").filter(|v| !v.is_null()) {
            out["file"] = json!(file.as_str().filter(|f| !f.is_empty()).ok_or_else(|| FabError::bad_request("'file' must name one file of the job's artifacts"))?);
        }
        Ok(out)
    }

    /// The submitter's word that it unpacked its job's artifacts and checked every file, naming the manifest it holds by its
    /// sha256. Only this marks the output on its verified location(s) as received; node gc may then take it before its days
    /// are over (node.gc_out_fetched_h). Another reader's copy does not stand for the submitter's.
    /// Resolves the exact same verified locations (`cold_outputs::artifact_places`) as `job.artifacts` fetch.
    fn op_job_artifacts_received(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let job = Self::authorized_job_read(ctx, actor, params)?;
        let manifest = req_str_any(params, &["manifest"])?;
        let mut marked = false;
        if job.submitted_by == actor && job.state.is_terminal() {
            let places = crate::cold_outputs::artifact_places(&job);
            let mut last_err = None;
            let mut any_ok = false;
            for place in &places {
                match ctx.engine.mark_artifacts_fetched_at(&place.host, &place.key, place.root.as_deref(), manifest) {
                    Ok(m) => {
                        any_ok = true;
                        marked |= m;
                    }
                    Err(e) if e.code == crate::ErrorCode::BadRequest => return Err(e),
                    Err(e) => last_err = Some(e),
                }
            }
            if !any_ok {
                if let Some(e) = last_err {
                    return Err(e);
                }
            }
        }
        Ok(json!({ "job_id": job.job_id, "marked": marked }))
    }

    pub(crate) fn artifact_key_of(job: &JobRecord) -> Option<&str> {
        job.current_attempt_id.as_deref()
            .or_else(|| job.extra.get("prior_effect_key").and_then(Value::as_str).filter(|s| !s.is_empty()))
    }

    fn op_job_preview(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let mut req = Self::parse_submit_request(params)?;
        if let Some(serves) = req.extra.remove("serves") {
            req.extra.insert("serves".to_owned(), crate::seat_lineage::normalize_from(ctx.config.fleet_global_dir(), serves));
        }
        let place_wait_s = {
            let guard = ctx.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
            ctx.policy.authorize(guard.as_ref(), actor, "job.submit", Some(&req.project), Some(&req.repo))?;
            Self::judge_land_key(ctx, guard.as_ref(), actor, params, &mut req);
            Self::take_suite(guard.as_ref(), &mut req, ctx.config.max_argv_items)?;
            Self::judge_p0(ctx, guard.as_ref(), params, &mut req)?;
            Self::refuse_unserved_step_plan(&req.command)?;
            // A preview may precede upload; only inspect a verified, already present source.
            let guard = if req.tip.is_some() {
                drop(guard);
                match Self::bind_job_source(ctx, &mut req) {
                    Ok(()) => {},
                    Err(e) if e.code == crate::ErrorCode::NotFound => {},
                    Err(e) => return Err(e),
                }
                let guard = ctx.lock_store()?;
                ctx.policy.authorize(guard.as_ref(), actor, "job.submit", Some(&req.project), Some(&req.repo))?;
                guard
            } else { guard };
            Self::resolve_and_authorize_sandbox_caps(ctx, guard.as_ref(), actor, &mut req, params)?;
            ctx.engine.grant_policy(guard.snapshot()).hub_port_place_wait_s
        };
        // The forward goes to the node the submit will be held to.
        ctx.engine.bind_to_booking(actor, &mut req)?;
        let (requires, _added) = ctx.engine.requested_requirements(&req, ctx.engine.classify_submit(&req)?.1.compiler_use == crate::compiler_use::CompilerUse::Rust)?;
        let gateway = BTreeMap::from([(
            crate::grant_release::DOOR_SETTING_HUB_PORT_PLACE_WAIT_S.to_owned(),
            place_wait_s,
        )]);
        let wait_s = crate::grant_release::door_hub_port_place_wait_s(&gateway);
        let wait_mode = params.get("wait").and_then(Value::as_bool).unwrap_or(false);
        let wall_ms = params.get("wall_ms").and_then(Value::as_u64).or_else(|| (!wait_mode).then_some(1));
        let quiet = params.get("quiet").and_then(Value::as_bool).unwrap_or(false);
        let (start, mut notes) = (std::time::Instant::now(), Vec::new());
        match crate::grant_release::hub_port_preview(
            &gateway, wall_ms, quiet,
            || ctx.engine.preview_in_line(actor, &req, &requires, start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)),
            || start.elapsed().as_secs_f64(),
            |secs| if wait_mode { std::thread::sleep(std::time::Duration::from_secs(secs)); },
            |msg| notes.push(msg.to_owned()),
        ) {
            Ok(ans) => Ok(json!({ "ok": true, "host": ans.transport_host, "transport_host": ans.transport_host, "hub_port_place_wait_s": wait_s })),
            Err(r) => {
                let code = if r.error == crate::grant_release::PLACEMENT_UNSATISFIABLE { crate::ErrorCode::PlacementUnsatisfiable } else { crate::ErrorCode::PlacementUnknown };
                Err(FabError::with_details(code, r.detail, json!({ "hub_port_place_wait_s": wait_s, "notes": notes })))
            }
        }
    }

    fn op_job_reconcile(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let project = params.get("project").and_then(Value::as_str);
        let repo = params.get("repo").and_then(Value::as_str);
        // An ended job has nothing to settle: said to whoever may read it, before the right is asked for.
        if let Some(job_id) = params.get("job").and_then(Value::as_str) {
            if let Ok(beyond) = Self::authorize_job(ctx, actor, params, job_id, "job.read") {
                let view = Self::job_view(ctx.lock_store()?.snapshot(), beyond, job_id)?;
                if let Some(state) = view.jobs.get(job_id).map(|job| &job.state).filter(|state| state.is_terminal()) {
                    let state = serde_json::to_value(state).unwrap_or_default();
                    return Err(FabError::conflict(format!("job {job_id} is already {}; there is nothing to settle", state.as_str().unwrap_or("ended"))));
                }
            }
        }
        {
            let guard = ctx.lock_store()?;
            ctx.policy
                .authorize(guard.as_ref(), actor, "job.reconcile", project, repo)?;
        }
        ctx.engine.reconcile_jobs()
    }

    // -----------------------------------------------------------------------
    // Status & Capacity (strictly read-only; NEVER mutates down-cache/store)
    // -----------------------------------------------------------------------

    fn op_placement_health(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        {
            let guard = ctx.lock_store()?;
            ctx.policy
                .authorize(guard.as_ref(), actor, "status.read", None, None)?;
        }
        let ts_ms = params
            .get("now_ms")
            .and_then(Value::as_u64)
            .unwrap_or_else(now_ms);
        let report = ctx.engine.run_placement_health_at(ts_ms)?;
        serde_json::to_value(report).map_err(FabError::from)
    }

    fn op_status_read(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy.authorize(guard.as_ref(), actor, "status.read", None, None)?;
        if params.get("waits").and_then(Value::as_bool) == Some(true) {
            return Self::status_waits(ctx, guard.as_ref(), actor, params);
        }
        if params.get("pass_overs").and_then(Value::as_bool) == Some(true) {
            return Self::status_pass_overs(ctx, guard.as_ref(), actor, params);
        }
        let snap = guard.snapshot();
        let history = params.get("history").and_then(Value::as_bool).unwrap_or(false);
        if history && params.get("limit").is_some_and(|v| !v.is_null()) {
            return Err(FabError::bad_request("--history and --limit are alternatives"));
        }
        let status_limit = crate::live_setting(&snap.settings, ctx.config, "read.status_limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        let history_rows = crate::live_setting(&snap.settings, ctx.config, "read.history_rows").and_then(Value::as_u64).unwrap_or(200) as usize;
        let per_node = match params.get("limit") {
            None | Some(Value::Null) => if history { history_rows } else { status_limit },
            Some(Value::String(s)) if s == "default" => status_limit,
            Some(v) => (v.as_u64().ok_or_else(|| FabError::bad_request("--limit needs a nonnegative whole number"))? as usize).min(history_rows),
        };
        let project_filter = params.get("project").and_then(Value::as_str).filter(|s| !s.is_empty());
        let admin = guard.get_principal(actor).is_some_and(|p| p.domain_admin);
        let scope = if admin { "all" } else { "granted" };
        if let Some(job_val) = params.get("job").filter(|v| !v.is_null()) {
            let job_id = job_val.as_str().filter(|s| !s.is_empty())
                .ok_or_else(|| FabError::bad_request("job must be a non-empty string"))?;
            let beyond = if snap.jobs.contains_key(job_id) { None } else { guard.job_beyond_snapshot(job_id)? };
            let job = beyond.as_ref().unwrap_or(snap).jobs.get(job_id)
                .filter(|j| project_filter.is_none_or(|p| j.project == p))
                .ok_or_else(|| FabError::not_found(format!("job '{job_id}' not found")))?;
            if !admin {
                ctx.policy.authorize(guard.as_ref(), actor, "job.read", Some(&job.project), Some(&job.repo))?;
            }
            let view = Self::job_view(snap, beyond, job_id)?;
            drop(guard);
            return Ok(json!({ "ok": true, "scope": scope, "job": Self::job_doc_of(ctx.engine, &view, job_id)? }));
        }
        let host_filter = params.get("host").and_then(Value::as_str).filter(|s| !s.is_empty());
        let now = now_ms();
        let job_visible = |j: &JobRecord| -> bool {
            project_filter.is_none_or(|p| j.project == p)
                && (admin || ctx.policy.holds_grant(guard.as_ref(), actor, "job.read", Some(&j.project), Some(&j.repo)))
        };
        let mut inflight_by_host: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        let mut done_by_host: BTreeMap<&str, Vec<&JobRecord>> = BTreeMap::new();
        let mut accepted: Vec<&JobRecord> = Vec::new();
        let (mut live_jobs, mut live_land_jobs) = (0usize, 0usize);
        for j in snap.jobs.values() {
            if j.state.is_live() {
                live_jobs += 1;
                if Self::is_land_or_forge_job(j) { live_land_jobs += 1; }
            }
            if !job_visible(j) { continue; }
            if j.state == JobState::Accepted {
                accepted.push(j);
            } else if let Some(h) = j.assigned_host.as_deref() {
                if j.state.is_live() {
                    inflight_by_host.entry(h).or_default().push(json!({
                        "id": j.job_id, "job_id": j.job_id, "project_id": j.project, "repo_id": j.repo,
                        "state": j.state, "kind": Self::job_kind_str(j),
                        "phase": j.extra.get("phase"), "reason": j.extra.get("reason"),
                        "waiting": j.extra.get("waiting"), "effect_key": j.extra.get("effect_key"),
                        "cpu_millicores": Self::job_cpu_millicores(j),
                        "grant": j.allocated_cores.max(j.min_cores).max(1),
                        "submitted_by": j.submitted_by, "since": j.created_ms as f64 / 1000.0,
                        "age_s": now.saturating_sub(j.created_ms) / 1000,
                        "serves": j.extra.get("serves"),
                    }));
                } else {
                    done_by_host.entry(h).or_default().push(j);
                }
            }
        }
        let mut by_exec: BTreeMap<&str, Vec<&NodeRecord>> = BTreeMap::new();
        let (mut online_nodes, mut pool_cores) = (0usize, 0u32);
        for node in snap.nodes.values() {
            if node.status == NodeStatus::Online {
                online_nodes += 1;
                pool_cores = pool_cores.saturating_add(node.total_cores);
            }
            by_exec.entry(Self::node_executor(node)).or_default().push(node);
        }
        let mut executors_doc = Vec::new();
        for (exec_id, nodes) in by_exec {
            let mut exec_nodes = Vec::new();
            for node in nodes {
                if host_filter.is_some_and(|h| node.host != h) { continue; }
                let held = snap.node_holds.get(&node.host).is_some_and(|h| h.expires_ms.is_none_or(|e| e > now));
                let excluded = node.extra.get("excluded").and_then(Value::as_bool).unwrap_or(false);
                let down_at = if node.status == NodeStatus::Down { node.last_seen_ms / 1000 } else { 0 };
                let inflight = inflight_by_host.remove(node.host.as_str()).unwrap_or_default();
                let mut done = done_by_host.remove(node.host.as_str()).unwrap_or_default();
                let newest_first = |a: &&JobRecord, b: &&JobRecord| {
                    b.finished_ms.unwrap_or(b.created_ms).cmp(&a.finished_ms.unwrap_or(a.created_ms))
                        .then_with(|| a.job_id.cmp(&b.job_id))
                };
                let total_done = done.len();
                // Counted by code and named after: a finished job costs no allocation, and only the shown ones are sorted.
                let mut exits: BTreeMap<(Option<i32>, &str), usize> = BTreeMap::new();
                for j in &done {
                    let word = match (j.exit_code, j.state) {
                        (Some(_), _) => "",
                        (None, JobState::Succeeded) => "succeeded",
                        (None, JobState::Failed) => "failed",
                        (None, _) => "cancelled",
                    };
                    *exits.entry((j.exit_code, word)).or_default() += 1;
                }
                let by_exit: BTreeMap<String, usize> = exits.into_iter()
                    .map(|((code, word), n)| (code.map_or_else(|| word.to_owned(), |c| c.to_string()), n)).collect();
                if done.len() > per_node {
                    done.select_nth_unstable_by(per_node, newest_first);
                    done.truncate(per_node);
                }
                done.sort_by(newest_first);
                let rows: Vec<Value> = done.into_iter().map(|j| {
                    let mut row = json!({
                        "id": j.job_id, "job_id": j.job_id, "project_id": j.project, "repo_id": j.repo,
                        "state": j.state, "exit_code": j.exit_code,
                        "reason": j.extra.get("reason"), "effect_key": j.extra.get("effect_key"),
                        "finished_at": j.finished_ms.map(|ms| ms as f64 / 1000.0),
                        "submitted_by": j.submitted_by,
                        "serves": j.extra.get("serves"),
                    });
                    if let Some(fc) = j.effective_failure_class() {
                        row[FAILURE_CLASS_KEY] = json!(fc.as_str());
                    }
                    row
                }).collect();
                exec_nodes.push(json!({
                    "node": node.host, "held": held, "excluded": excluded, "down_at": down_at,
                    "inflight": inflight, "rows": rows,
                    "finished": { "total": total_done, "by_exit": by_exit, "truncated": total_done > rows.len(), "limit": rows.len() },
                }));
            }
            if !exec_nodes.is_empty() {
                executors_doc.push(json!({ "executor": exec_id, "nodes": exec_nodes }));
            }
        }
        Self::sort_accepted_jobs(&mut accepted);
        let queued: Vec<Value> = accepted.iter().enumerate().map(|(idx, job)| {
            let held_or_booked = Self::held_or_booked_pin(ctx.engine, ctx.config, snap, job, now);
            let last_reason = job.extra.get("last_reason").and_then(Value::as_str);
            let blocker = held_or_booked.as_ref().map(|(h, n, o)| crate::engine::pin_blocker(h, n, o, last_reason));
            Self::build_queued_row(ctx.engine, snap, job, now, idx + 1, blocker.as_ref())
        }).collect();
        let caller_waits = Self::caller_waits_doc(&queued);
        let visible = (!admin).then(|| snap.jobs.values().filter(|j| job_visible(j)).map(|j| j.project.as_str()).collect::<BTreeSet<_>>());
        let shares = Self::build_shares_doc(snap, ctx, now, pool_cores, visible.as_ref());
        Ok(json!({
            "ok": true, "now": now as f64 / 1000.0, "scope": scope,
            "executors": executors_doc, "queued": queued, "caller_waits": caller_waits,
            "shares": shares, "sizes": [], "sizes_unmetered": Self::sizes_unmetered_none(),
            "domain_id": snap.domain_id, "writer_epoch": snap.writer_epoch,
            "live_jobs": live_jobs, "live_land_jobs": live_land_jobs, "total_jobs": snap.jobs.len(),
            "online_nodes": online_nodes, "total_nodes": snap.nodes.len(),
            "active_bookings": snap.bookings.values().filter(|b| b.is_live_at(now)).count(),
            "active_holds": snap.node_holds.len() + snap.red_holds.len(),
            "admission_closed": ctx.admission_closed.load(Ordering::SeqCst),
            "dispatch_paused": ctx.engine.is_dispatch_paused(),
        }))
    }

    fn status_waits(ctx: &RpcContext<'_>, store: &dyn FabStore, actor: &str, params: &Value) -> Result<Value, FabError> {
        let snap = store.snapshot();
        let setting = |key: &str, configured: u64| snap.settings.get(key).and_then(Value::as_u64).filter(|n| *n >= 1).unwrap_or(configured);
        let ceiling = setting("read.waits_window_max_s", ctx.config.read_waits_window_max_s);
        let default_window = setting("read.waits_window_s", ctx.config.read_waits_window_s).min(ceiling);
        let window = match params.get("window_s") {
            None | Some(Value::Null) => default_window,
            Some(v) => v.as_u64().filter(|w| (1..=ceiling).contains(w)).ok_or_else(|| FabError::bad_request(format!(
                "window_s needs a whole number of seconds from 1 to read.waits_window_max_s ({ceiling})"
            )))?,
        };
        let now_s = now_ms() as f64 / 1000.0;
        let until = match params.get("until") {
            None | Some(Value::Null) => now_s.floor() as u64 + 1, // through the current second: the window's end is exclusive
            Some(v) => v.as_u64().filter(|u| *u > window).ok_or_else(|| FabError::bad_request("until needs a whole epoch second"))?,
        };
        let project = params.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
        let admin = store.get_principal(actor).is_some_and(|p| p.domain_admin);
        let readable = |j: &JobRecord| {
            project.is_none_or(|p| j.project == p)
                && (admin || ctx.policy.holds_grant(store, actor, "job.read", Some(&j.project), Some(&j.repo)))
        };
        let mut waits = crate::queue_waits::read(snap, readable, until.saturating_sub(window), until, now_s);
        if let Some(obj) = waits.as_object_mut() {
            obj.insert("window_default_s".to_owned(), json!(default_window));
        }
        Ok(json!({ "ok": true, "now": now_s, "scope": if admin { "all" } else { "granted" }, "waits": waits }))
    }

    /// `status.read` with `pass_overs: true` (read-only): the placement pass-over table (`crate::pass_overs`), every
    /// refusal as (job, rule key, host, cores short) over a stretch of passes, and each rule's waiting minutes, for the
    /// rows whose last pass falls in the last `window_s` seconds (default and ceiling `placement.pass_over_keep_s`). A
    /// caller who is not a domain admin sees the rows of jobs it may read (`job.read` on the job's project and repo).
    fn status_pass_overs(ctx: &RpcContext<'_>, store: &dyn FabStore, actor: &str, params: &Value) -> Result<Value, FabError> {
        let snap = store.snapshot();
        let keep_s = snap.settings.get(crate::pass_overs::KEEP_S).or_else(|| ctx.config.extra.get(crate::pass_overs::KEEP_S))
            .and_then(Value::as_u64).unwrap_or(crate::pass_overs::DEFAULT_KEEP_S).max(1);
        let window = match params.get("window_s") {
            None | Some(Value::Null) => keep_s,
            Some(v) => v.as_u64().filter(|w| (1..=keep_s).contains(w)).ok_or_else(|| FabError::bad_request(format!(
                "window_s needs a whole number of seconds from 1 to placement.pass_over_keep_s ({keep_s})"
            )))?,
        };
        let now = now_ms();
        let admin = store.get_principal(actor).is_some_and(|p| p.domain_admin);
        let project = params.get("project").and_then(Value::as_str).filter(|p| !p.is_empty());
        let rows = ctx.engine.read_pass_overs(now.saturating_sub(window.saturating_mul(1000)), |r| {
            project.is_none_or(|p| r.project == p) && (admin || snap.jobs.get(&r.job).is_some_and(|j|
                ctx.policy.holds_grant(store, actor, "job.read", Some(&j.project), Some(&j.repo))))
        });
        Ok(json!({ "ok": true, "now": now / 1000, "window_s": window, "scope": if admin { "all" } else { "granted" }, "pass_overs": rows }))
    }

    fn op_capacity_read(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        #[derive(Default)]
        struct HostRun {
            jobs: usize, claimed: u64, busy: f64, unread: usize, ids: Vec<String>, idle: Vec<Value>,
            idle_cores: u64, use_and_margin: u64, protected_width: u64, held_back: u64,
            sample_unavailable: u64, young: u64, grant_unavailable: u64,
            meter_rejected: BTreeMap<crate::grant_release::MeterRejection, usize>,
            meter: crate::resource_meter::LiveNode,
        }

        let guard = ctx.store.lock().map_err(|_| FabError::internal("store lock poisoned"))?;
        ctx.policy.authorize(guard.as_ref(), actor, "capacity.read", None, None)?;
        let snap = guard.snapshot();
        let now = now_ms();
        let now_s = now as f64 / 1000.0;
        let admin = guard.get_principal(actor).is_some_and(|p| p.domain_admin);
        let scope = if admin { "all" } else { "granted" };
        let project_filter = params.get("project").and_then(Value::as_str).filter(|s| !s.is_empty());
        let want_hosts = Self::parse_host_filter(params);
        let can_read = |j: &JobRecord| admin || ctx.policy.holds_grant(guard.as_ref(), actor, "job.read", Some(&j.project), Some(&j.repo));
        let job_visible = |j: &JobRecord| project_filter.is_none_or(|p| j.project == p) && can_read(j);
        let mut meter = crate::resource_meter::LiveMeter::new(|key| snap.settings.get(key).or_else(|| ctx.config.extra.get(key)));
        let inventory_error = ctx.inventory_error.lock().ok().and_then(|g| g.clone());
        let mut running_by_host: BTreeMap<&str, HostRun> = BTreeMap::new();
        for j in snap.jobs.values().filter(|j| j.state.is_live() && j.state != JobState::Accepted) {
            let Some(h) = j.assigned_host.as_deref() else { continue; };
            let slot = running_by_host.entry(h).or_default();
            slot.jobs += 1;
            let cores = if j.allocated_cores > 0 { j.allocated_cores } else { j.min_cores };
            slot.claimed += u64::from(cores);
            match ctx.engine.busy_of(&j.job_id) { Some(b) => slot.busy += b, None => slot.unread += 1 }
            let visible = job_visible(j);
            if visible { slot.ids.push(j.job_id.clone()); }
            // Account for every claim, including hidden jobs. During a resize the ledger and the
            // grant may disagree: never attribute the old grant's idle cores to the new width.
            let Some(split) = ctx.engine.claim_decision_of(snap, j, now_s).filter(|s| s.held == cores) else {
                slot.grant_unavailable += u64::from(cores);
                // The grant ledger and the job's cores disagree: a resize in flight. Counted once.
                *slot.meter_rejected.entry(crate::grant_release::MeterRejection::GrantMismatch).or_insert(0) += 1;
                continue;
            };
            if let Some(reason) = split.meter_rejection {
                *slot.meter_rejected.entry(reason).or_insert(0) += 1;
                if reason == crate::grant_release::MeterRejection::Young {
                    slot.meter.observe_young(u64::from(cores));
                }
            }
            if let Some(busy) = split.meter_cores { slot.meter.observe(u64::from(cores), busy); }
            slot.held_back += u64::from(split.held_back);
            slot.sample_unavailable += u64::from(split.sample_unavailable);
            slot.young += u64::from(split.young);
            slot.use_and_margin += u64::from(split.use_and_margin);
            slot.protected_width += u64::from(split.protected_width);
            if let Some(ic) = split.idle {
                slot.idle_cores += u64::from(ic.idle());
                let (job, seat) = if visible { (json!(j.job_id), json!(j.submitted_by)) } else { (Value::Null, Value::Null) };
                slot.idle.push(json!({
                    "job": job, "seat": seat, "priority": j.priority, "claimed": ic.held, "used": (ic.used * 100.0).round() / 100.0,
                    "reclaimable": ic.idle(), "window_s": ic.window_s.round(),
                }));
            }
        }
        let (mut total_cores, mut used_cores, mut free_cores, mut placed_jobs) = (0u32, 0u32, 0u32, 0usize);
        let mut per_node = Vec::new();
        let stall_bar = snap
            .settings
            .get(fleetd_infra::settings_spec::fab::PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT.key)
            .filter(|v| fleetd_infra::settings_spec::fab::PLACEMENT_ADMIT_IO_PRESSURE_MAX_PCT.kind.admissible(v))
            .and_then(Value::as_f64)
            .or(ctx.config.capacity_stall_bar)
            .unwrap_or(100.0);
        let reserves = crate::reserves::Policy::read(&snap.settings, &ctx.config.extra);
        let visits = crate::visit::rows(ctx.config).0;
        for node in snap.nodes.values() {
            if want_hosts.as_ref().is_some_and(|want| !want.contains(node.host.as_str())) { continue; }
            let (used, _) = ctx.engine.used_cores_on_host_live(snap, &node.host);
            let wanted = ctx.engine.wanted_cores(&node.host, now);
            if node.status == NodeStatus::Online {
                total_cores = total_cores.saturating_add(node.total_cores);
                used_cores = used_cores.saturating_add(used);
            }
            let run = running_by_host.remove(node.host.as_str()).unwrap_or_default();
            placed_jobs += run.jobs;
            let active_hold = snap.node_holds.get(&node.host).filter(|h| h.expires_ms.is_none_or(|e| e > now));
            let held = active_hold.is_some();
            // A game hold lends the player's idle threads (crate::reserves), and placement reads the node's CPU window to do
            // it: its probe and CPU source show, as an unheld node's do. Any other hold fences the node, and shows none.
            let fenced = held && !active_hold.is_some_and(|h| reserves.lend && reserves.is_game_hold(h));
            let excluded = node.extra.get("excluded").and_then(Value::as_bool).unwrap_or(false);
            let probe_state = node.extra.get("probe_state").and_then(Value::as_str);
            // Nothing probes a visited computer (crate::visit): its state says so, and no older reading stands as its probe.
            let visited = crate::visit::visited(&visits, node);
            let state = if excluded {
                "EXCLUDED"
            } else if held {
                "MAINT"
            } else {
                match node.status {
                    NodeStatus::Online if visited => "VISITED",
                    NodeStatus::Online => probe_state
                        .filter(|s| matches!(*s, "LATE" | "NO_ANSWER" | "UNREACHABLE"))
                        .unwrap_or("UP"),
                    NodeStatus::Sleeping => "SLEEPING",
                    NodeStatus::Maintenance => "MAINT",
                    NodeStatus::Down => "DOWN",
                }
            };
            let online_cpus = Self::node_extra_u32(node, "threads").unwrap_or(node.total_cores);
            let (reserve_ram_gb, threads) = node.reserve().at(now_s);
            let reserve_cores = threads.unwrap_or_default();
            let inventory_error = inventory_error.as_ref().filter(|(host, _)| host == &node.host).map(|(_, why)| why);
            let budget_cores = node.total_cores.saturating_sub(reserve_cores)
                .min(Self::node_extra_u32(node, "budget_cores").unwrap_or(node.total_cores));
            let (shut, shut_note) = crate::engine::shut_cpus(snap, node);
            let claim_cores = Self::node_extra_u32(node, "quiet_cores")
                .filter(|&q| q > 0).map_or(budget_cores, |q| budget_cores.min(q)).min(node.total_cores.saturating_sub(shut));
            let core_speed = node.extra.get("core_speed").and_then(Value::as_f64)
                .or_else(|| node.extra.get("capabilities").and_then(|c| c.get("core_speed")).and_then(Value::as_f64))
                .or_else(|| node.catalog_speed_milli.or(node.measured_speed_milli).map(|m| f64::from(m) / 1000.0));
            let mut holds_list = Vec::new();
            if let Some(h) = active_hold {
                holds_list.push(json!({
                    "source": "maint", "cores": node.total_cores,
                    "expires_at": h.expires_ms.map(|e| e / 1000),
                    "reason": crate::node_lifecycle::display_maint_reason(&h.reason),
                    "holder": h.holder,
                }));
            }
            // A RED hold is no maintenance: it holds no cores, and the node reads as it is.
            if let Some(h) = snap.red_holds.get(&node.host).filter(|h| crate::node_drain::live(h, now)) {
                holds_list.push(json!({
                    "source": "red", "cores": 0, "expires_at": h.expires_ms.map(|e| e / 1000), "reason": h.reason, "holder": h.holder,
                }));
            }
            for b in snap.bookings.live_on(&node.host, now) {
                // The cores the booking holds now, as placement counts them (engine.rs `wanted_cores`): a whole booking the node's
                // every core, a core booking the cores it names.
                let booked = if b.is_yielded() {
                    0
                } else {
                    b.booked_cores().unwrap_or(if b.is_whole() { u64::from(node.total_cores) } else { 0 })
                };
                // whole: the booking holds the whole node now (a yielded one gave its node back to placement).
                holds_list.push(json!({
                    "source": "book", "cores": booked, "expires_at": b.expires_ms / 1000,
                    "reason": b.reason, "holder": b.owner,
                    "whole": b.is_whole() && !b.is_yielded(), "yielded": b.is_yielded(),
                }));
            }
            // Every hold says its keeper's name beside the id, which stays as it is for programs.
            for hold in &mut holds_list {
                let name = hold["holder"].as_str().and_then(|who| crate::sqlite_store::account_name(who, &snap.principals)).map(str::to_owned);
                if let Some(name) = name { hold["holder_name"] = json!(name); }
            }
            let stalled = node_stalled_text(node, stall_bar);
            let sampled_at = node.extra.get("sampled_at").and_then(Value::as_f64)
                .or_else(|| node.measured_at_ms.map(|ms| ms as f64 / 1000.0))
                .or_else(|| (node.last_seen_ms > 0).then_some(node.last_seen_ms as f64 / 1000.0));
            let stale_s = node.extra.get("stale_s").and_then(Value::as_f64)
                .or_else(|| sampled_at.map(|sa| (now_s - sa).max(0.0)));
            // A held node reads MAINT whatever its probe says: a game node whose probe fails shows no reading either.
            let probe_failed = matches!(state, "DOWN" | "SLEEPING" | "NO_ANSWER" | "UNREACHABLE")
                || (held && (node.status != NodeStatus::Online || matches!(probe_state, Some("NO_ANSWER" | "UNREACHABLE"))));
            let load = node
                .measured_load_1m
                .or_else(|| node.extra.get("load").and_then(Value::as_f64))
                .or_else(|| node.extra.get(crate::probe::REMOTE_PROBE_LOAD_KEY).and_then(Value::as_f64))
                .filter(|v| v.is_finite() && *v >= 0.0);
            let load_source = if fenced || excluded || probe_failed || visited {
                None
            } else {
                node.extra
                    .get("load_source")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        if node.measured_idle_pct.is_some() {
                            Some("proc_stat")
                        } else if node.cpu_pressure_some_pct.is_some() && node.measured_at_ms.is_some() {
                            // A remote answer's CPU PSI rides beside its loadavg; only a measured reading is PSI-sourced.
                            Some("psi")
                        } else if load.is_some() {
                            Some("loadavg")
                        } else {
                            None
                        }
                    })
            };
            let sample_age_s = load_source
                .and_then(|_| stale_s.filter(|s| s.is_finite()).map(|s| s.max(0.0).round() as u64));
            let probe = if fenced || excluded || probe_failed || visited {
                Value::Null
            } else {
                // Cumulative Fab CPU, not the current jobs' rolling means or a placement input.
                // Difference only increasing sample times on the same host and fence; a reset is unknown.
                let compute_cpu = (node.status == NodeStatus::Online && probe_state == Some("UP"))
                    .then(|| crate::probe::compute_cpu_sample(node))
                    .flatten();
                json!({
                    "compute_cpu": compute_cpu,
                    "load": load,
                    "measured_idle_pct": node.measured_idle_pct,
                    "memory_available_bytes": (node.memory_available_bytes > 0).then_some(node.memory_available_bytes),
                    "disk_mb": (node.disk_total_bytes > 0).then_some(node.disk_total_bytes.saturating_sub(node.disk_used_bytes) / (1024 * 1024)),
                    "cpu_pressure_pct": node.cpu_pressure_some_pct, "io_pressure_pct": node.io_pressure_full_pct,
                    "memory_pressure_pct": node.memory_pressure_full_pct, "stall_source": node.stall_source,
                    "stalled": stalled, "online_cpus": online_cpus, "sampled_at": sampled_at, "stale_s": stale_s,
                })
            };
            let probe_error = if matches!(state, "DOWN" | "SLEEPING" | "NO_ANSWER" | "UNREACHABLE" | "LATE") {
                node.down_reason.clone()
                    .or_else(|| node.extra.get("reason").and_then(Value::as_str).map(str::to_owned))
                    .or_else(|| Some(format!("node state {state}")))
            } else {
                None
            };
            // Unclaimed cores, not a placement promise. Only the engine knows which reserves a given ask can borrow.
            let free = if held || excluded || node.status != NodeStatus::Online || crate::probe::unreachable(node) { 0 } else {
                claim_cores.saturating_sub(used).saturating_sub(wanted)
            };
            free_cores = free_cores.saturating_add(free);
            let free_obj = json!({ "cores": f64::from(free) });
            // A game hold's node takes a whole gate on its game loan (crate::reserves::Policy::game_borrower).
            let room = if fenced || excluded || visited || node.status != NodeStatus::Online || (held && probe_failed) {
                crate::engine::GateRoom { cores: Some(0), basis: "blocked", busy_per_thread: None, memory_room_bytes: None }
            } else if state != "UP" && !held {
                crate::engine::GateRoom { cores: None, basis: "unknown", busy_per_thread: None, memory_room_bytes: None }
            } else {
                ctx.engine.whole_gate_room(guard.as_ref(), node, actor)
            };
            let (whole_gate_room_cores, whole_gate_room_basis) = (room.cores, room.basis);
            // The land driver's word for a gate's room on a game's loan (scripts/land reads MAINT + held + this + the room,
            // never the hold's reason): a live lending game hold, an answering probe and room above 0.
            let whole_gate_game_loan = held && !fenced && !excluded && !probe_failed && whole_gate_room_cores.is_some_and(|c| c > 0);
            let executor = Self::node_executor(node);
            let gc = ctx.node_gc.project_for_node(executor, &node.host);
            meter.node(&node.host, executor, run.jobs, run.claimed, &run.meter);
            per_node.push(json!({
                "visited": visited, "off": crate::node_power::off_on_purpose(snap, node, now).map(|(off, _)| off),
                // Whether `fab down` has a switch for this node: a reader offers it nowhere else.
                "power_bound": ctx.node_power.is_some_and(|p| p.has_switch(&node.host)),
                "host": node.host, "status": node.status, "state": state, "held": held, "excluded": excluded,                "executor": executor, "online_cpus": online_cpus, "reserve_cores": reserve_cores,
                "reserve_ram_gb": reserve_ram_gb, "inventory_error": inventory_error,
                "budget_cores": budget_cores, "claim_cores": claim_cores, "core_speed": core_speed,
                "holds": holds_list, "probe": probe, "probe_error": probe_error, "shut_note": shut_note,
                // Beside `probe`, which a held node that does not answer shows none of (probe::ProbeSilence).
                "probe_silence": node.extra.get(crate::probe::PROBE_SILENCE_KEY), "gc": gc, "free": free_obj,
                "whole_gate_room_cores": whole_gate_room_cores, "whole_gate_room_basis": whole_gate_room_basis,
                "whole_gate_game_loan": whole_gate_game_loan,
                // The rest of what a whole gate's admission reads here (engine::GateRoom), so a reader counts the gates that
                // would place, not the cores: the top-level gate_admission holds the bar and the land gates' memory need.
                "gate_admission": { "busy_per_thread": room.busy_per_thread, "memory_room_bytes": room.memory_room_bytes },
                "load_source": load_source, "sample_age_s": sample_age_s,
                "running": {
                    "jobs": run.jobs, "cores": run.claimed as f64, "claimed_cores": run.claimed as f64,
                    "claim_by_reason": {
                        "use_and_margin": run.use_and_margin, "protected_width": run.protected_width,
                        "held_back": run.held_back, "sample_unavailable": run.sample_unavailable, "young": run.young,
                        "grant_unavailable": run.grant_unavailable, "reclaimable": run.idle_cores,
                    },
                    "busy_cores": (run.busy * 100.0).round() / 100.0, "busy_unread": run.unread, "ids": run.ids,
                    "idle_claims": run.idle, "reclaimable_cores": run.idle_cores,
                    "meter_rejected_by_reason": run.meter_rejected.iter().map(|(r, n)| (
                        match r {
                            crate::grant_release::MeterRejection::GrantMismatch => "grant_mismatch",
                            crate::grant_release::MeterRejection::Unmetered => "unmetered",
                            crate::grant_release::MeterRejection::TooFewPoints => "too_few_points",
                            crate::grant_release::MeterRejection::ShortSpan => "short_span",
                            crate::grant_release::MeterRejection::StaleNewest => "stale_newest",
                            crate::grant_release::MeterRejection::Gap => "gap",
                            crate::grant_release::MeterRejection::Young => "young",
                            crate::grant_release::MeterRejection::Invalid => "invalid",
                        },
                        *n,
                    )).collect::<BTreeMap<_, _>>(),
                },
                "total_cores": node.total_cores, "used_cores": used, "free_cores": free, "wanted_cores": wanted,
                "io_pressure_pct": node.io_pressure_full_pct, "memory_pressure_pct": node.memory_pressure_full_pct,
                "stall_source": node.stall_source, "stalled": stalled,
            }));
            // Outside the row above, which is as long as its macro expands.
            if let Some(row) = per_node.last_mut() { row[crate::engine::drive_wear::KEY] = json!(snap.drive_wear.get(&node.host)); }
        }
        let (mut queued_oldest_s, mut unplaced_jobs, mut pin_waiting_total, mut hard_pinned_total) = (None::<u64>, 0usize, 0usize, 0usize);
        let mut holds_map: BTreeMap<(String, String, String), (usize, u64)> = BTreeMap::new();
        let mut hards_map: BTreeMap<String, (usize, u64)> = BTreeMap::new();
        let mut queued_rows = Vec::new();
        let mut pools: BTreeSet<Option<&str>> = BTreeSet::new();
        let mut accepted: Vec<&JobRecord> = Vec::new();
        // Count pre-push TEST gates here only, not as LAND for status or shutdown.
        let counts_for_land = |job: &JobRecord| Self::is_land_or_forge_job(job)
            || (job.extra.get("kind").and_then(Value::as_str) == Some("TEST") && ctx.engine.is_push_proof_gate(job));
        let (mut land_queued, mut land_oldest_s) = (0usize, 0u64);
        for job in snap.jobs.values().filter(|j| j.state == JobState::Accepted) {
            accepted.push(job);
        }
        Self::sort_accepted_jobs(&mut accepted);
        let mut visible_seq = 0usize;
        let mut oldest_waiter: Option<(u64, &JobRecord)> = None;
        for job in accepted {
            let wait_s = job.waited_ms(now) / 1000;
            if counts_for_land(job) {
                land_queued += 1;
                land_oldest_s = land_oldest_s.max(wait_s);
            }
            let exec = job.extra.get("executor").and_then(Value::as_str)
                .or_else(|| job.extra.get("placement").and_then(|p| p.get("executor")).and_then(Value::as_str))
                .unwrap_or("nodes");
            pools.insert(Some(exec));
            let held_or_booked = Self::held_or_booked_pin(ctx.engine, ctx.config, snap, job, now);
            let last_reason = job.extra.get("last_reason").and_then(Value::as_str);
            let blocker_json = held_or_booked.as_ref().map(|(h, n, o)| crate::engine::pin_blocker(h, n, o, last_reason));
            let is_pin_blocker = blocker_json.as_ref().and_then(|b| b.get("kind")).and_then(Value::as_str) == Some("pin");
            if job_visible(job) {
                visible_seq += 1;
                queued_rows.push(Self::build_queued_row(ctx.engine, snap, job, now, visible_seq, blocker_json.as_ref()));
            }
            // The site meter classifies by the stack door's one caller-held predicate (fleetd-bones
            // stack_pass::queue_hold over this job's row): a pin blocker, else a strict pin to a named host. A
            // hard pin whose booked host refused it for another reason (a disk blocker) is still the caller's
            // hold; a meter that called it fab contradicted the visible row and made the site queue unreadable.
            let kept_by_exclusions = ctx.engine.kept_by_its_exclusions(snap, job, now);
            if ctx.engine.its_box_is_kept(snap, job, now) {
                meter.wait_box_kept(wait_s);
            } else if is_pin_blocker || Self::row_hard_pinned(ctx.engine, job) || kept_by_exclusions {
                meter.wait_caller_held(wait_s);
            } else {
                meter.wait_fab(wait_s);
                if oldest_waiter.is_none_or(|(age, prev)| (wait_s, &job.job_id) > (age, &prev.job_id)) {
                    oldest_waiter = Some((wait_s, job));
                }
            }
            if is_pin_blocker {
                if let Some(key) = held_or_booked {
                    pin_waiting_total += 1;
                    let e = holds_map.entry(key).or_insert((0, 0));
                    e.0 += 1; e.1 = e.1.max(wait_s);
                }
            } else if held_or_booked.is_none() && ctx.engine.pin_hard(job.strict, &job.extra) && job.pin_host.is_some() {
                hard_pinned_total += 1;
                let e = hards_map.entry(job.pin_host.clone().unwrap_or_default()).or_insert((0, 0));
                e.0 += 1; e.1 = e.1.max(wait_s);
            } else if !kept_by_exclusions {
                unplaced_jobs += 1;
                queued_oldest_s = Some(queued_oldest_s.map_or(wait_s, |cur| cur.max(wait_s)));
            }
        }
        let idle_up = per_node.iter().filter(|n| {
            n["state"] == "UP" && n["held"] == false && n["running"]["jobs"].as_u64() == Some(0)
                && (pools.contains(&None) || n["executor"].as_str().is_some_and(|e| pools.contains(&Some(e))))
        }).count();
        let pin_waiting: Vec<Value> = holds_map.into_iter().map(|((h, n, o), (j, w))| json!({ "host": h, "node": n, "owner": o, "jobs": j, "oldest_wait_s": w })).collect();
        let hard_pinned: Vec<Value> = hards_map.into_iter().map(|(h, (j, w))| json!({ "host": h, "jobs": j, "oldest_wait_s": w })).collect();
        let oldest = queued_oldest_s.unwrap_or(0);
        let idle_part = if unplaced_jobs > 0 && idle_up > 0 { format!(" while {idle_up} node(s) idle") } else { String::new() };
        let mut tail = String::new();
        for p in &pin_waiting { tail.push_str(&format!("; waiting on its pin: {} to {} ({} by {}), oldest {}", p["jobs"], p["host"].as_str().unwrap_or(""), p["node"].as_str().unwrap_or(""), p["owner"].as_str().unwrap_or(""), fmt_age_s(p["oldest_wait_s"].as_u64().unwrap_or(0)))); }
        for h in &hard_pinned { tail.push_str(&format!("; hard-pinned by its caller: {} to {}, oldest {}", h["jobs"], h["host"].as_str().unwrap_or(""), fmt_age_s(h["oldest_wait_s"].as_u64().unwrap_or(0)))); }
        let unplaced_reading = format!("{unplaced_jobs} queued, oldest {}{idle_part}{tail}", fmt_age_s(oldest));
        let visible = (!admin).then(|| snap.jobs.values().filter(|j| job_visible(j)).map(|j| j.project.as_str()).collect::<BTreeSet<_>>());
        let caller_waits = Self::caller_waits_doc(&queued_rows);
        let land_placed = snap.jobs.values().filter(|j| j.state.is_live() && j.state != JobState::Accepted && counts_for_land(j)).count();
        // The largest memory need placement gave a land gate the caller sees, live or started in the last hour (its kind's
        // learned peak, else its ask): what one more gate's need is likely to be against each node's memory_room_bytes.
        const GATE_NEED_WINDOW_MS: u64 = 3_600_000;
        let gate_memory_need = snap.jobs.values()
            .filter(|j| counts_for_land(j) && job_visible(j) && (j.state.is_live() || j.created_ms >= now.saturating_sub(GATE_NEED_WINDOW_MS)))
            .filter_map(|j| j.extra.get("memory_need_bytes").or_else(|| j.extra.get("memory_ask_bytes")).and_then(Value::as_u64))
            .max();
        const ENDED_FAILURES_WINDOW_S: u64 = 3600;
        let ended_cutoff_ms = now.saturating_sub(ENDED_FAILURES_WINDOW_S * 1000);
        let (mut n_ended, mut n_ok, mut n_fail, mut n_cancel, mut n_infra, mut n_test) =
            (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        // Every project's, whoever asks: counts that name no job, as unplaced_jobs and land_placement are.
        for j in snap.jobs.values().filter(|j| j.state.is_terminal()) {
            let ended_at_ms = j.finished_ms.unwrap_or(j.updated_ms);
            if ended_at_ms < ended_cutoff_ms {
                continue;
            }
            n_ended += 1;
            match j.state {
                JobState::Succeeded => n_ok += 1,
                JobState::Cancelled => n_cancel += 1,
                JobState::Failed => {
                    n_fail += 1;
                    match j.effective_failure_class() {
                        Some(FailureClass::Infra) => n_infra += 1,
                        Some(FailureClass::Test) => n_test += 1,
                        None => {}
                    }
                }
                _ => {}
            }
        }
        // The minutes jobs waited in the last day while a node had room for them (pass_overs::BESIDE_ROOM), read off their
        // records, so a restart loses none; over fewer hours when older finished jobs are on disk alone.
        const BESIDE_WINDOW_MS: u64 = 86_400_000;
        let beside_since = now.saturating_sub(BESIDE_WINDOW_MS).max(snap.finished_held_since_ms.unwrap_or(0));
        let beside_room_s: u64 = snap.jobs.values().filter(|j| !j.state.is_terminal() || j.finished_ms.unwrap_or(j.updated_ms) >= beside_since)
            .filter_map(|j| j.extra.get(crate::pass_overs::WAITED_ON_KEY)).map(crate::pass_overs::beside_room_s).sum();
        let meter = meter.finish(if project_filter.is_some() { "granted" } else { scope }, queued_rows.len());
        let mut doc = json!({
            "ok": true, "now": now_s, "scope": scope, "caller_waits": caller_waits, "sizes": [],
            "sizes_unmetered": Self::sizes_unmetered_none(),
            "land_placement": { "scope": scope, "queued": land_queued, "placed": land_placed, "oldest_wait_s": land_oldest_s },
            "gate_admission": { "runq_bound": ctx.engine.gate_runq_bound(snap), "memory_need_bytes": gate_memory_need },
            "ended_failures": {
                "window_s": ENDED_FAILURES_WINDOW_S, "scope": "all", "ended": n_ended,
                "succeeded": n_ok, "failed": n_fail, "cancelled": n_cancel,
                "infra_failed": n_infra, "test_failed": n_test,
            },
            "meter": meter, "monitor_cycle_health": null,
            "total_cores": total_cores, "used_cores": used_cores, "free_cores": free_cores,
            "land_reserve_cores": ctx.config.land_reserve_cores, "queued_oldest_s": queued_oldest_s,
            "unplaced_jobs": unplaced_jobs, "idle_up": idle_up, "unplaced_reading": unplaced_reading,
            "placement": { "queued": unplaced_jobs, "placed": placed_jobs, "oldest_wait_s": oldest, "pin_waiting": pin_waiting_total, "hard_pinned": hard_pinned_total,
                "beside_room_min": beside_room_s / 60, "beside_room_h": now.saturating_sub(beside_since) / 3_600_000 },
            "pin_waiting": pin_waiting, "hard_pinned": hard_pinned, "queued": queued_rows,
            "shares": Self::build_shares_doc(snap, ctx, now, total_cores, visible.as_ref()), "nodes": per_node,
        });
        if let Some(here) = crate::engine::drive_wear::of_no_node(snap) { doc[crate::engine::drive_wear::KEY] = here.clone(); }
        // The site timer's directory may filter out the oldest job. Ignore that filter, never a read grant.
        // Keep the meter anonymous and the alarm row free of commands and free-form holder notes.
        if let Some((age, job)) = oldest_waiter.filter(|(_, job)| can_read(job)) {
            doc["placement"]["oldest_waiter"] = json!({"job_id":job.job_id, "project_id":job.project,
                "waited_s":age, "reason":site_wait_reason(job)});
        }
        let settings = snap.settings.clone();
        // The policy's digest encodes and hashes the whole configuration, which no writer changes: the lock is let go first.
        drop(guard);
        let mut fabd = Self::service_identity(ctx.config, &settings);
        fabd["started_at_ms"] = json!(ctx.engine.started_at_ms());
        let (exe, root) = (std::env::current_exe().ok(), ctx.config.data_dir.parent());
        if let Some((live, line)) = exe.as_deref().and_then(|e| e.parent()?.parent()).zip(root).and_then(|(release, root)| crate::fabd_node::live_note(release, root)) {
            fabd["live_commit"] = json!(live);
            fabd["live_note"] = json!(line);
        }
        doc["fabd"] = fabd;
        Ok(doc)
    }

    fn node_executor(node: &NodeRecord) -> &str {
        node.executor.as_deref().unwrap_or(if node.host == "local" { "local" } else { "nodes" })
    }

    fn node_extra_u32(node: &NodeRecord, key: &str) -> Option<u32> {
        node.extra.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
    }

    fn parse_host_filter(params: &Value) -> Option<BTreeSet<&str>> {
        match params.get("host") {
            Some(Value::String(s)) if !s.is_empty() => Some(BTreeSet::from([s.as_str()])),
            Some(Value::Array(arr)) => {
                let set: BTreeSet<&str> = arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect();
                (!set.is_empty()).then_some(set)
            }
            _ => None,
        }
    }

    fn sort_accepted_jobs(jobs: &mut [&JobRecord]) {
        jobs.sort_by(|a, b| a.line_since_ms().cmp(&b.line_since_ms()).then_with(|| a.job_id.cmp(&b.job_id)));
    }

    fn job_cpu_millicores(job: &JobRecord) -> u64 {
        job.extra.get("resources").and_then(|r| r.get("cpu_millicores")).and_then(Value::as_u64)
            .filter(|&millicores| millicores > 0)
            .unwrap_or_else(|| u64::from(job.max_cores.max(job.min_cores).max(1)) * 1000)
    }

    fn job_kind_str(job: &JobRecord) -> &str {
        job.extra.get("kind").and_then(Value::as_str).filter(|s| !s.is_empty() && *s != "default")
            .unwrap_or(if job.land_priority { "LAND" } else { "TEST" })
    }

    fn job_priority_str(job: &JobRecord) -> &str {
        if job.priority.is_empty() { crate::DEFAULT_JOB_PRIORITY } else { job.priority.as_str() }
    }

    /// The queued row's hard pin as the stack door reads it (fleetd-bones stack_pass::hard_pin): the row's
    /// placement.strict (strict_reason, or true) is set and truthy, and placement.host names a host.
    fn row_hard_pinned(engine: &JobEngine, job: &JobRecord) -> bool {
        if !engine.pin_hard(job.strict, &job.extra) || job.pin_host.as_deref().is_none_or(str::is_empty) {
            return false;
        }
        match job.extra.get("strict_reason") {
            None => true,
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(o)) => !o.is_empty(),
            Some(Value::Null) => false,
        }
    }

    fn held_or_booked_pin(engine: &JobEngine, config: &FabConfig, snap: &crate::store::StoreSnapshot, job: &JobRecord, now: u64) -> Option<(String, String, String)> {
        job.pin_host.as_deref().and_then(|h| {
            // After patience the node no longer binds a preference. A stale pin blocker
            // would exclude this job from open demand even if placement.strict is null.
            if !engine.pin_hard(job.strict, &job.extra) && now.saturating_sub(job.entered_ms()) >= engine.pin_patience_ms(snap) {
                return None;
            }
            // A RED hold keeps only land work waiting there.
            let land = JobEngine::land_work_under(config, job);
            if let Some(hold) = crate::node_drain::holds_on(snap, h, now).find(|hold| land || !crate::node_drain::is_red(hold)) {
                return Some((h.to_owned(), "held".to_owned(), hold.holder.clone()));
            }
            let booking = snap.bookings.live_on(h, now).filter(|b| !b.holds_cards_only()).max_by_key(|b| b.is_whole() && !b.is_yielded())?;
            Some((h.to_owned(), "booked".to_owned(), booking.owner.clone()))
        })
    }

    fn job_waiting_on(engine: &JobEngine, job: &JobRecord, now: u64, snap: &crate::store::StoreSnapshot) -> Option<String> {
        // The patiences count from the job's last entry to the queue, as placement counts them.
        let wait_s = now.saturating_sub(job.entered_ms()) / 1000;
        // A wish (a preferred node, FAB_AVOID_HOSTS) is its caller's wait only within the patience: past it the job is placed
        // as any other, and what holds it then is its reason.
        let patience = engine.pin_patience_ms(snap) / 1000;
        let wished = wait_s < patience;
        let mut parts = Vec::new();
        if let Some(pin) = job.pin_host.as_deref().filter(|s| !s.is_empty() && (wished || engine.pin_hard(job.strict, &job.extra))) {
            let by = job.extra.get("serves").and_then(|s| s["seat"].as_str()).unwrap_or(&job.submitted_by);
            let mut s = format!("pinned to {pin} by {by}");
            if engine.pin_hard(job.strict, &job.extra) {
                let why = job.extra.get("strict_reason").and_then(Value::as_str).unwrap_or("strict");
                s.push_str(&format!(", hard: {why}"));
                // Use the actual dispatch verdict, including the node's ability to drain. A timer alone
                // would announce a hold even on a node that is down, resting or booked away.
                if let Some((_, note)) = job.extra.get("last_reason").and_then(Value::as_str)
                    .and_then(|r| r.rsplit_once(crate::engine::PIN_NOTE)) {
                    s.push_str("; ");
                    s.push_str(note);
                }
            } else {
                if job.strict { s.push_str(&format!(", a preference: {}", crate::engine::VERB_PIN_WHY)); }
                s.push_str(&format!(", {wait_s} s of {patience} s patience; {}", crate::engine::hold_it_there(pin)));
            }
            parts.push(s);
        }
        if !job.exclude_hosts.is_empty() {
            parts.push(format!("excluding {} (FAB_EXCLUDE_HOSTS)", job.exclude_hosts.join(", ")));
        }
        let avoid: Vec<&str> = job.extra.get(crate::engine::AVOID_HOSTS_KEY).and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        if !avoid.is_empty() && wished {
            parts.push(format!("avoiding {} (FAB_AVOID_HOSTS), {wait_s} s of {patience} s patience", avoid.join(", ")));
        }
        if let Some(floor) = job.extra.get("min_core_speed_milli").and_then(Value::as_u64) {
            parts.push(format!("floor {}", floor as f64 / 1000.0));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    fn build_queued_row(
        engine: &JobEngine,
        snap: &crate::store::StoreSnapshot,
        job: &JobRecord,
        now: u64,
        seq: usize,
        blocker: Option<&Value>,
    ) -> Value {
        let wait_s = job.waited_ms(now) / 1000;
        let exec = job.extra.get("executor").and_then(Value::as_str)
            .or_else(|| job.extra.get("placement").and_then(|p| p.get("executor")).and_then(Value::as_str))
            .unwrap_or("nodes");
        // The job record preserves the submitted WHY. Alarm readers take any truthy
        // queued placement.strict as a hard pin, so publish the effective constraint.
        let strict_val = if engine.pin_hard(job.strict, &job.extra) { job.extra.get("strict_reason").cloned().unwrap_or(json!(true)) } else { Value::Null };
        let cpu_millicores = Self::job_cpu_millicores(job);
        let cpu_min_millicores = job.extra.get("resources").and_then(|r| r.get("cpu_min_millicores"))
            .and_then(Value::as_u64).filter(|&millicores| millicores > 0)
            .unwrap_or_else(|| u64::from(job.min_cores.max(1)) * 1000);
        let res_slots = job.extra.get("resources").and_then(|r| r.get("slots")).and_then(Value::as_u64).unwrap_or(1);
        json!({
            "id": job.job_id, "job_id": job.job_id, "project_id": job.project, "repo_id": job.repo,
            "kind": Self::job_kind_str(job), "seq": seq, "tries": job.requeue_count,
            "cpu_millicores": cpu_millicores, "cores": cpu_millicores as f64 / 1000.0,
            "reason": job.extra.get("last_reason").and_then(Value::as_str),
            "priority": Self::job_priority_str(job), "waited_s": wait_s,
            "executor": exec, "submitted_by": job.submitted_by,
            "serves": job.extra.get("serves"),
            "resources": { "cpu_millicores": cpu_millicores, "cpu_min_millicores": cpu_min_millicores, "slots": res_slots },
            // floor_kept_off (JobEngine::floor_kept_off): the nodes a hard speed floor keeps this job off whatever their load,
            // by placement's own rule, so a reader (fleetd fab-alarm's claims legs) need not re-derive the floor from its knobs.
            "placement": { "host": job.pin_host, "strict": strict_val, "executor": exec, "floor_kept_off": engine.floor_kept_off(snap, job),
                "kept_by_exclusions": engine.kept_by_its_exclusions(snap, job, now) },
            "queue": { "blocker": blocker, "waited_s": wait_s, "waiting_on": Self::job_waiting_on(engine, job, now, snap) },
        })
    }

    fn caller_waits_doc(queued_rows: &[Value]) -> Value {
        let (mut jobs, mut oldest) = (0usize, None::<u64>);
        for row in queued_rows {
            if row.get("queue").and_then(|q| q.get("waiting_on")).and_then(Value::as_str).is_some() {
                jobs += 1;
                let w = row.get("queue").and_then(|q| q.get("waited_s")).and_then(Value::as_u64).unwrap_or(0);
                oldest = Some(oldest.map_or(w, |cur| cur.max(w)));
            }
        }
        json!({ "jobs": jobs, "oldest_s": oldest })
    }

    fn build_shares_doc(snap: &crate::store::StoreSnapshot, ctx: &RpcContext<'_>, now: u64, pool_cores: u32, visible: Option<&BTreeSet<&str>>) -> Value {
        let config = ctx.config;
        let alarm_min = crate::live_setting(&snap.settings, config, "fab.share_alarm_min").and_then(Value::as_u64).unwrap_or(10);
        let mut waiter = None;
        let weights = crate::live_setting(&snap.settings, config, "fab.shares");
        let weight = |p: &str| weights.and_then(|w| w.get(p)).and_then(Value::as_u64).unwrap_or(1);
        let (mut used, mut waiting) = (BTreeMap::<&str, u64>::new(), BTreeMap::<&str, (u64, usize, u64)>::new());
        for job in snap.jobs.values() {
            if job.state == JobState::Accepted {
                let since = now.saturating_sub(job.waited_ms(now));
                let slot = waiting.entry(job.project.as_str()).or_insert((0, 0, since));
                slot.0 = slot.0.saturating_add(Self::job_cpu_millicores(job));
                slot.1 += 1;
                slot.2 = slot.2.min(since);
                // Keep every wait above. Look for a second possible host only for a job old enough
                // to lead the alarm: even without a pin, exclusions can leave just one host.
                let age = (now - since) / 1000;
                let candidate = Some((age, job.project.as_str()));
                if age > alarm_min.saturating_mul(60) && candidate > waiter
                    && !Self::row_hard_pinned(ctx.engine, job)
                    && Self::held_or_booked_pin(ctx.engine, config, snap, job, now).is_none()
                    && ctx.engine.has_share_options(snap, job)
                {
                    waiter = candidate;
                }
            } else if job.state.is_live() {
                let entry = used.entry(job.project.as_str()).or_default();
                *entry = entry.saturating_add(u64::from(job.allocated_cores.max(job.min_cores).max(1)).saturating_mul(1000));
            }
        }
        let active: BTreeSet<&str> = used.keys().chain(waiting.keys()).copied().collect();
        let total = active.iter().map(|p| weight(p)).fold(0u64, u64::saturating_add).max(1);
        let rows: Vec<Value> = active.iter().map(|p| {
            let (w, queued) = (weight(p), waiting.get(p));
            json!({ "project": p, "name": p, "weight": w, "cores_in_use": used.get(p).copied().unwrap_or(0) as f64 / 1000.0,
                    "cores_waiting": queued.map_or(0.0, |q| q.0 as f64 / 1000.0), "jobs_waiting": queued.map_or(0, |q| q.1),
                    "oldest_wait_s": queued.map(|q| now.saturating_sub(q.2) / 1000),
                    "share_cores": (f64::from(pool_cores) * w as f64 / total as f64 * 10.0).round() / 10.0 })
        }).collect();
        let num = |r: &Value, k: &str| r[k].as_f64().unwrap_or(0.0);
        let hog = waiter.and_then(|(_, project)| rows.iter()
            .filter(|r| r["project"] != project && num(r, "cores_in_use") > 2.0 * num(r, "share_cores"))
            .max_by(|a, b| (num(a, "cores_in_use") / num(a, "share_cores").max(0.1))
                .total_cmp(&(num(b, "cores_in_use") / num(b, "share_cores").max(0.1)))));
        let seen = |r: &Value| visible.is_none_or(|v| r["project"].as_str().is_some_and(|p| v.contains(p)));
        let alarm = waiter.zip(hog).map(|((age, project), h)| format!(
            "SHARE-ALARM {} has waited {} min (fab.share_alarm_min {alarm_min}) while {} holds {} cores, more than twice its share of {}",
            if visible.is_none_or(|v| v.contains(project)) { project } else { "a project" }, age / 60,
            if seen(h) { h["name"].as_str().unwrap_or("") } else { "another project" }, h["cores_in_use"], h["share_cores"]));
        let rows: Vec<Value> = rows.into_iter().filter(|r| seen(r)).collect();
        json!({ "pool_cores": pool_cores, "projects": rows, "alarm": alarm, "alarm_min": alarm_min })
    }

    fn sizes_unmetered_none() -> Value {
        json!({ "kinds": 0, "runs": 0, "why": [] })
    }

    fn service_identity(config: &FabConfig, live: &BTreeMap<String, Value>) -> Value {
        static COMMIT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let commit = COMMIT.get_or_init(|| {
            let root = std::env::current_exe().ok()?.parent()?.parent()?.to_path_buf();
            let (bytes, _) = fleetd_infra::fs::read_no_follow(&root.join("artifact-manifest.json"), 1 << 20, false).ok()?;
            let commit = serde_json::from_slice::<Value>(&bytes).ok()?.get("commit")?.as_str()?.to_owned();
            (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(commit)
        });
        let mut policy = serde_json::to_value(config).unwrap_or(Value::Null);
        if let Some(fields) = policy.as_object_mut() {
            for place in ["data_dir", "socket_path", "domain_id"] {
                fields.remove(place);
            }
        }
        let body = serde_json::to_vec(&policy).unwrap_or_default();
        let shown = |m: &BTreeMap<String, Value>| m.iter().filter(|(k, _)| EFFECTIVE_POLICY_PREFIXES.iter().any(|p| k.starts_with(p)))
            .map(|(k, v)| (k.clone(), v.clone())).collect::<serde_json::Map<String, Value>>();
        let live_shown = shown(live);
        let live_read: serde_json::Map<String, Value> = live_shown.keys().map(|k| (k.clone(), json!(Self::reads_live(k)))).collect();
        json!({ "release_commit": commit, "policy_digest": format!("sha256:{}", sha256_hex(&body)),
                "policy": shown(&config.policy_read), "live": live_shown, "live_read": live_read })
    }

    /// Whether a placement reader consults a live config.set of `key` (the store's settings over the policy fabd started
    /// with), as its entry in the fab catalog says, else read off the readers: Some(true) where one does, Some(false) where the only reader is the config fabd started with, None where
    /// this fabd cannot say. Read off the readers: the engine's live_setting and snap.settings reads, the grant
    /// policy's live keys (JobEngine::grant_policy), the calm gate's live keys, the reserves table, and the toggles
    /// config.set hands the engine at once. None answers false: a key named nowhere here counts from fabd's next start,
    /// which is what `counts` tells the one who sets or asks it.
    pub(crate) fn reads_live(key: &str) -> Option<bool> {
        if let Some(how) = fleetd_infra::settings_read::fab_row(key).and_then(|row| row.get("fabd_reads")) { return (how == "live").then_some(true); }
        (READ_LIVE.contains(&key) || crate::grant_release::live_key(key) || crate::gate_calm::live_key(key) || crate::placement_health::live_key(key) || crate::reserves::validate(key, &Value::Null).is_some()
            || crate::node_drain::SETTINGS.iter().any(|(k, _)| *k == key)
            || key == crate::job_kinds::TABLE_KEY || crate::light_node::validate(key, &Value::Null).is_some()
            || crate::retention::KEYS.contains(&key)).then_some(true)
    }

    /// When a value set for `key` counts.
    fn counts(key: &str) -> &'static str { if Self::reads_live(key) == Some(true) { "now" } else { "from fabd's next start" } }

    // -----------------------------------------------------------------------
    // Nodes / Power / Book / Maint / Disk
    // -----------------------------------------------------------------------

    /// Whom a job serves, as one word: the seat and lane its submit carried ("seat/lane", the seat alone when it named no lane), or "unnamed" when it named neither — never its submitted_by, which is the submitter's credential (a principal id like prn_…, or laptop/laptop-box) and reads as an owner it is not.
    fn served_word(job: &JobRecord) -> String {
        let serves = job.extra.get("serves");
        let named: Vec<&str> = ["seat", "lane"]
            .iter()
            .filter_map(|key| serves.and_then(|s| s.get(*key)).and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect();
        if named.is_empty() { "unnamed".to_owned() } else { named.join("/") }
    }

    fn op_node_list(ctx: &RpcContext<'_>) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        let snap = guard.snapshot();
        let mut active = BTreeMap::<&str, (usize, u64, Vec<String>)>::new();
        for job in snap.jobs.values() {
            if job.state.is_live() && job.state != JobState::Accepted {
                if let Some(host) = job.assigned_host.as_deref() {
                    let (count, cores, serves) = active.entry(host).or_insert((0, 0, Vec::new()));
                    *count += 1;
                    *cores += u64::from(job.allocated_cores);
                    let word = Self::served_word(job);
                    if !serves.contains(&word) {
                        serves.push(word);
                    }
                }
            }
        }
        let now = now_ms();
        let speeds = crate::measured_speed::measured_speeds(snap, now, &crate::measured_speed::SpeedPolicy::of(ctx.config));
        let visits = crate::visit::rows(ctx.config).0;
        let nodes = snap
            .nodes
            .values()
            .map(|node| {
                let mut row = Self::node_observation_row(node)?;
                // Nothing probes a visited computer: no reading of one is no sign it is down.
                if crate::visit::visited(&visits, node) {
                    (row["up"], row["probe_state"], row["visited"], row["reason"]) = (json!(true), json!("VISITED"), json!(true), Value::Null);
                }
                if let Some(lent) = ctx.config.node_contact.lent(&node.host) { row["lent"] = lent.doc(); }
                let speed = speeds.get(&node.host);
                if let Some(m) = speed {
                    row["measured_wall_ratio"] = json!(m.wall_ratio());
                }
                row["measured_speed"] = json!(speed.map(|m| {
                    let declared = node.catalog_speed_milli.filter(|&c| c > 0).map(|c| f64::from(c) / 1000.0);
                    json!({ "declared": declared, "speed": declared.unwrap_or(1.0) * m.factor, "factor": m.factor,
                        "comparisons": m.comparisons, "weight": m.weight })
                }));
                let load = active.get(node.host.as_str());
                let (jobs, cores) = load.map_or((0, 0), |(count, cores, _)| (*count, *cores));
                row["serves"] = json!(load.map_or_else(Vec::new, |(_, _, serves)| serves.clone()));
                let hold = snap
                    .node_holds
                    .get(&node.host)
                    .filter(|hold| hold.expires_ms.is_none_or(|expires| expires > now));
                row["jobs"] = json!(jobs);
                row["job_cores"] = json!(cores);
                row["wanted_cores"] = json!(ctx.engine.wanted_cores(&node.host, now));
                row["hold"] = serde_json::to_value(hold)?;
                if let Some(drives) = snap.drive_wear.get(&node.host) { row[crate::engine::drive_wear::KEY] = drives.clone(); }
                Ok(row)
            })
            .collect::<Result<Vec<_>, FabError>>()?;
        let queued = snap
            .jobs
            .values()
            .filter(|j| j.state == JobState::Accepted)
            .count();
        Ok(json!({
            "ok": true,
            "nodes": nodes,
            crate::engine::drive_wear::KEY: crate::engine::drive_wear::of_no_node(snap),
            "queued": queued,
            "read_at": now / 1000,
            "bookings": snap
                .bookings
                .values()
                .filter(|b| b.is_live_at(now))
                .collect::<Vec<_>>(),
        }))
    }

    fn node_observation_row(node: &NodeRecord) -> Result<Value, FabError> {
        let up = node.extra.get("up").and_then(Value::as_bool);
        let state = node.extra.get("probe_state").and_then(Value::as_str);
        let no_answer = node.extra.get("no_answer").and_then(Value::as_bool);
        let pending = node.extra.get("probe_pending").and_then(Value::as_bool) == Some(true);
        let (up, state) = match (up, state, no_answer) {
            (Some(true), None | Some("UP"), None | Some(false)) => (true, "UP"),
            (Some(up), Some("LATE"), None | Some(false)) if pending => (up, "LATE"),
            (Some(false), None | Some("NO_ANSWER"), Some(true)) => (false, "NO_ANSWER"),
            (Some(false), Some("UNREACHABLE"), None | Some(false)) => (false, "UNREACHABLE"),
            _ => (false, "UNKNOWN"),
        };
        let mut row = serde_json::to_value(node)?;
        let remote_load = row.as_object_mut().and_then(|fields| fields.remove(crate::probe::REMOTE_PROBE_LOAD_KEY));
        if let Some(load) = remote_load.filter(|_| up) {
            row["load"] = load;
        }
        row["node"] = json!(node.host);
        if let Some(sp) = node.extra.get("spill_lpc").or_else(|| node.extra.get("capabilities").and_then(|c| c.get("spill_lpc"))) {
            row["spill_lpc"] = sp.clone();
        }
        if let Some(obj) = row.as_object_mut() {
            if obj.get("executor").is_none_or(Value::is_null) {
                obj.insert(
                    "executor".to_owned(),
                    json!(if node.host == "local" { "local" } else { "nodes" }),
                );
            }
            if obj.get("disk_free_mb").is_none_or(Value::is_null) && node.disk_total_bytes > 0 {
                let free_mb = node.disk_total_bytes.saturating_sub(node.disk_used_bytes) / (1024 * 1024);
                obj.insert("disk_free_mb".to_owned(), json!(free_mb));
            }
            obj.remove("mem_free_mb");
            if !obj.get("roles").is_some_and(Value::is_array) {
                let roles = node
                    .extra
                    .get("capabilities")
                    .and_then(|c| c.get("roles"))
                    .and_then(Value::as_array)
                    .cloned()
                    .or_else(|| {
                        node.labels.get("roles").map(|s| {
                            s.split(',')
                                .map(str::trim)
                                .filter(|r| !r.is_empty())
                                .map(|r| json!(r))
                                .collect::<Vec<_>>()
                        })
                    })
                    .or_else(|| {
                        node.labels
                            .get("role")
                            .map(|s| s.trim())
                            .filter(|r| !r.is_empty())
                            .map(|r| vec![json!(r)])
                    })
                    .unwrap_or_default();
                obj.insert("roles".to_owned(), Value::Array(roles));
            }
            let fallback_hot_path = node
                .extra
                .get("hot_dir")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    node.extra
                        .get("capabilities")
                        .and_then(|c| c.get("hot_root"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    node.extra
                        .get("node_root")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|r| format!("{}/hot", r.trim_end_matches('/')))
                });
            let hot_is_null_or_absent = obj.get("hot").is_none_or(Value::is_null);
            if let Some(hot_obj) = obj.get_mut("hot").and_then(Value::as_object_mut) {
                let needs_path = hot_obj
                    .get("path")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty);
                let path_val = needs_path
                    .then(|| {
                        fallback_hot_path.or_else(|| {
                            hot_obj
                                .get("mount")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                    })
                    .flatten();
                if let Some(p) = path_val {
                    hot_obj.insert("path".to_owned(), json!(p));
                }
            } else if let Some(p) = fallback_hot_path.filter(|_| hot_is_null_or_absent) {
                obj.insert(
                    "hot".to_owned(),
                    json!({ "state": "ok", "mount": p, "path": p }),
                );
            }
            if let Some(ms) = node
                .measured_at_ms
                .filter(|_| obj.get("sampled_at").is_none_or(Value::is_null))
            {
                obj.insert("sampled_at".to_owned(), json!(ms / 1000));
            }
            if let Some(boot) = (obj.get("executor").and_then(Value::as_str) == Some("local")
                && obj
                    .get("boot_id")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty))
            .then(crate::daemon::read_local_boot_id)
            .flatten()
            {
                obj.insert("boot_id".to_owned(), json!(boot));
            }
            let boot_val = obj.get("boot_id").cloned().unwrap_or(Value::Null);
            let sampled_val = obj.get("sampled_at").cloned().unwrap_or(Value::Null);
            let cu_is_null_or_absent = obj.get("compute_usage").is_none_or(Value::is_null);
            if let Some(cu) = obj.get_mut("compute_usage").and_then(Value::as_object_mut) {
                let builders = cu.entry("builders".to_owned()).or_insert_with(|| json!({}));
                if let Some(b) = builders.as_object_mut() {
                    if b.get("boot_id")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                        && boot_val.as_str().is_some_and(|s| !s.is_empty())
                    {
                        b.insert("boot_id".to_owned(), boot_val);
                    }
                    if b.get("sampled_at").is_none_or(Value::is_null) && !sampled_val.is_null() {
                        b.insert("sampled_at".to_owned(), sampled_val);
                    }
                }
            } else if up && cu_is_null_or_absent {
                obj.insert(
                    "compute_usage".to_owned(),
                    json!({
                        "user": { "cpu_usec": Value::Null, "memory_bytes": Value::Null },
                        "docker": { "cpu_usec": Value::Null, "memory_bytes": Value::Null },
                        "total": { "cpu_usec": Value::Null, "memory_bytes": Value::Null },
                        "builders": { "boot_id": boot_val, "sampled_at": sampled_val },
                    }),
                );
            }
        }
        row["up"] = json!(up);
        row["probe_state"] = json!(state);
        row["no_answer"] = json!(state == "NO_ANSWER");
        if state == "UNKNOWN" {
            if row["reason"].as_str().is_none_or(str::is_empty) {
                row["reason"] = json!("fabd: no completed node probe");
            }
        }
        Ok(row)
    }

    fn op_node_holds(ctx: &RpcContext<'_>, params: &Value) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        let snap = guard.snapshot();
        let now = now_ms();
        let now_s = now / 1000;
        let mut holds: Vec<Value> = snap.node_holds.values().chain(snap.red_holds.values()).chain(snap.under_holds.values().flatten())
            .filter(|h| h.expires_ms.is_none_or(|e| e > now))
            .map(|h| {
                let mut row = serde_json::to_value(h)?;
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("node".to_owned(), json!(h.host));
                    obj.insert("until".to_owned(), h.expires_ms.map_or(Value::Null, |e| json!(e / 1000)));
                    obj.insert(
                        "reason".to_owned(),
                        json!(crate::node_lifecycle::display_maint_reason(&h.reason)),
                    );
                    let exec = snap.nodes.get(&h.host)
                        .map_or(if h.host == "local" { "local" } else { "nodes" }, Self::node_executor);
                    obj.entry("executor".to_owned()).or_insert_with(|| json!(exec));
                }
                Ok(row)
            })
            .collect::<Result<Vec<_>, FabError>>()?;
        let g = ctx.config.fleet_global_dir();
        for b in snap.bookings.values().filter(|b| b.is_live_at(now)) {
            let holder = crate::seat_lineage::current_name(g, &b.owner);
            holds.push(json!({
                "host": b.host,
                "node": b.host,
                "until": b.expires_ms / 1000,
                "reason": b.reason,
                "holder": holder,
                "book": named_book(g, b, &snap.principals),
            }));
        }
        let displaced: Vec<Value> = snap.displaced_bookings.values()
            .filter(|b| b.is_live_at(now))
            .map(|b| json!({
                "host": b.host,
                "node": b.host,
                "until": b.expires_ms / 1000,
                "book": crate::engine::JobEngine::booking_doc(b),
            }))
            .collect();
        // Rounds booked for a later hour hold nothing yet: apart, so no reader of `holds` takes one for a booking in force.
        let planned: Vec<Value> = snap.bookings.values().filter(|b| b.is_planned_at(now))
            .map(|b| json!({ "host": b.host, "until": b.expires_ms / 1000, "book": named_book(g, b, &snap.principals) }))
            .collect();
        let mut reply = json!({ "ok": true, "holds": holds, "displaced": displaced, "planned": planned, "read_at": now_s });
        if params.get("ended").and_then(Value::as_bool).unwrap_or(false) {
            let hours = match params.get("hours").filter(|v| !v.is_null()) {
                Some(v) => v.as_u64().filter(|&n| n >= 1).ok_or_else(|| FabError::bad_request("--hours is a whole number of hours from 1"))?,
                None => ctx.config.book_ended_list_hours,
            };
            let since = now_s.saturating_sub(hours.saturating_mul(3600));
            let mut ended: Vec<&crate::store::BookingEndRecord> = snap.booking_ends.iter().filter(|e| e.ended_at >= since).collect();
            ended.reverse();
            reply["ended"] = serde_json::to_value(ended)?;
        }
        Ok(reply)
    }

    /// `fab node remove NODE`: drop the record of a node fab no longer has, with its ended holds and bookings. An inventory
    /// reload only adds and refreshes, so nothing else takes one out, and a hold with an end let pinned jobs back in after it.
    fn op_node_remove(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let host = req_str_any(params, &["node", "host"])?;
        let now = now_ms();
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        // A lent machine's jobs end or move first, then fab's folder and key line go there, then its record (crate::lent).
        if ctx.config.node_contact.lent(host).is_some() {
            let row = crate::lent::leave(ctx.config, host, &format!("{actor} took it out"), params.get("now").and_then(Value::as_bool).unwrap_or(false))?;
            let running = crate::node_drain::running_on(guard.snapshot(), ctx.config, host);
            return Ok(json!({ "ok": true, "node": host, "leaving": true, "lent": row.doc(), "running": running, "wait_s": crate::lent::LEAVE_WAIT_S }));
        }
        let snap = guard.snapshot();
        if !snap.nodes.contains_key(host) {
            return Err(FabError::not_found(format!("node '{host}' not found")));
        }
        let refused = |why: String| Err(FabError::new(crate::ErrorCode::Conflict, format!("{host} stays: {why}")));
        if host == "local" || ctx.config.local_executor_host.as_deref() == Some(host) {
            return refused("it is this fabd's own host".to_owned());
        }
        if ctx.config.node_contact.has_row(host) {
            return refused("the node inventory still names it; take its row out first (fabd reads the inventory again within 30 s)".to_owned());
        }
        let jobs: Vec<String> = snap.jobs.values().filter(|j| j.state.is_live()).filter_map(|j| {
            let how = if j.assigned_host.as_deref() == Some(host) { "runs there" } else if j.pin_host.as_deref() == Some(host) { "waits pinned to it" } else { return None };
            Some(format!("{} {how}", j.job_id))
        }).collect();
        if !jobs.is_empty() { return refused(jobs.join(", ")); }
        // A node carries several bookings: every standing one, a displaced or planned one too, keeps its record.
        if let Some(b) = snap.bookings.on(host).iter().filter(|b| b.stands(now)).chain(snap.displaced_bookings.on(host).iter().filter(|b| b.stands(now))).max_by_key(|b| b.expires_ms) {
            return refused(format!("{} has it booked for {} more min (fab book {host} end)", b.owner, b.expires_ms.saturating_sub(now) / 60_000));
        }
        let hold = forget_node(guard.snapshot_mut(), host);
        guard.commit()?;
        eprintln!("fabd: node {host}: record removed by {actor}");
        Ok(json!({ "ok": true, "node": host, "host": host, "removed": true, "hold": hold.as_ref().map(crate::node_drain::hold_doc) }))
    }

    fn op_node_register(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let host = req_str(params, "host")?;
        let total_cores = params
            .get("total_cores")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                FabError::bad_request("node.register needs total_cores, a whole number 1 or more")
            })?;
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if !guard.snapshot().nodes.contains_key(host) {
            if let Some(why) = enrol_refusal(ctx.config, host, params.get("executor").and_then(Value::as_str)) {
                return Err(FabError::bad_request(why));
            }
        }
        let catalog_speed_milli = params
            .get("catalog_speed_milli")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let sibling_max_cpu_weight = params
            .get("sibling_max_cpu_weight")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let fab_slice_cpu_weight = params
            .get("fab_slice_cpu_weight")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let executor = params
            .get("executor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut extra = BTreeMap::new();
        for key in ["reserve_ram_gb", "reserve_threads", "reserve_situational", "capabilities", "volumes", "spill_lpc", "auto_place"] {
            if let Some(value) = params.get(key) { extra.insert(key.to_owned(), value.clone()); }
        }
        // First registration (including the inventory pass) is not a live probe. Only the
        // node prober can populate this key, just as on subsequent inventory refreshes.
        if let Some(caps) = extra.get_mut("capabilities").and_then(Value::as_object_mut) {
            caps.remove(crate::requirements::PROBE);
        }
        for key in ["roles", "hot", "compute_usage", "sampled_at", "disk_free_mb", "scratch_free_mb"] {
            if let Some(value) = params.get(key).filter(|v| !v.is_null()) {
                extra.insert(key.to_owned(), value.clone());
            }
        }
        for key in ["node_root", "hot_dir"] {
            if let Some(path) = params.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                extra.insert(key.to_owned(), Value::String(path.to_owned()));
            }
        }
        let mut node = NodeRecord {
            host: host.to_owned(),
            total_cores,
            status: NodeStatus::Online,
            pinned_project: None,
            maintenance_reason: None,
            down_reason: None,
            labels: BTreeMap::new(),
            last_seen_ms: now_ms(),
            disk_total_bytes: 0,
            disk_used_bytes: 0,
            memory_total_bytes: params
                .get("memory_total_bytes")
                .and_then(Value::as_u64)
                .or_else(|| {
                    params
                        .get("ram_gb")
                        .and_then(Value::as_u64)
                        .map(|g| g.saturating_mul(crate::BYTES_PER_GIB))
                })
                .unwrap_or(0),
            memory_available_bytes: 0,
            memory_slice_max_bytes: None,
            tmp_tmpfs_mb: params
                .get("tmp_tmpfs_mb")
                .or_else(|| params.get("capabilities").and_then(|c| c.get("tmp_tmpfs_mb")))
                .and_then(Value::as_u64),
            gc_runs: 0,
            measured_load_1m: None,
            measured_speed_milli: None,
            catalog_speed_milli,
            measured_idle_pct: None,
            cpu_pressure_some_pct: None,
            measured_wall_ratio: None,
            measured_at_ms: None,
            sibling_max_cpu_weight,
            fab_slice_cpu_weight,
            executor,
            io_pressure_full_pct: None,
            memory_pressure_full_pct: None,
            stall_source: None,
            extra,
        };
        // Its readings (load, speed, pressure, disk, memory) are read as any report's; a reading time with no reading
        // still stands.
        node.apply_report(NodeStatus::Online, params);
        if node.measured_at_ms.is_none() {
            node.measured_at_ms = params.get("measured_at_ms").and_then(Value::as_u64);
        }
        if let Some(prev) = guard.snapshot().nodes.get(host) {
            if node.executor.is_none() {
                node.executor.clone_from(&prev.executor);
            }
            if node.executor == prev.executor && crate::probe::unreachable(prev) {
                crate::probe::remember_unreachable(&mut node);
            }
            for key in ["boot_id", "fence", crate::probe::PROBE_SILENCE_KEY] {
                if let Some(v) = prev.extra.get(key) {
                    node.extra.insert(key.to_owned(), v.clone());
                }
            }
        }
        // Compare against the old binding before publishing a replacement boot. Otherwise
        // its first probe sees a match and silently reuses the previous boot's fence.
        if let Some(boot) = params.get("boot_id").and_then(Value::as_str) {
            crate::probe::bind_boot(&mut node, boot);
        }
        guard
            .snapshot_mut()
            .nodes
            .insert(host.to_owned(), node.clone());
        guard.commit()?;
        Ok(json!({ "node": node }))
    }

    fn op_node_book(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let host = params.get("node").or_else(|| params.get("host"))
            .and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or_else(|| FabError::bad_request("missing or empty 'host'"))?;
        { let guard = ctx.lock_store()?; ctx.policy.authorize(guard.as_ref(), actor, "node.book", None, None)?; }
        if params.get("release").and_then(Value::as_bool).unwrap_or(false) {
            if ["id", "holder"].into_iter().any(|key| params.get(key).is_some_and(|v| !v.is_null())) {
                // A named legacy release must select the same booking (including a displaced one) as `end`.
                let mut end = params.clone();
                end["action"] = json!("end");
                return ctx.engine.book_node_action(host, actor, &end);
            }
            return ctx.engine.release_booking(host, actor, params.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
        }
        let mut reply = ctx.engine.book_node_action(host, actor, params)?;
        if let Some(who) = reply.get("book").and_then(|book| book["holder"].as_str()) {
            let name = crate::sqlite_store::holder_name(who, &ctx.lock_store()?.snapshot().principals);
            let name = crate::seat_lineage::current_name(ctx.config.fleet_global_dir(), &name);
            reply["book"]["holder"] = json!(name);
        }
        Ok(reply)
    }

    fn op_node_pin(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let host = req_str(params, "host")?;
        let project = params
            .get("project")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut guard = ctx.lock_store()?;
        ctx.policy
            .authorize(guard.as_ref(), actor, "node.pin", None, None)?;
        let node = guard
            .snapshot_mut()
            .nodes
            .get_mut(host)
            .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
        node.pinned_project = project.clone();
        guard.commit()?;
        Ok(json!({ "host": host, "pinned_project": project }))
    }

    fn op_node_gc(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let host = req_str_any(params, &["host", "node"])?;
        let dry = params
            .get("dry")
            .or_else(|| params.get("dry_run"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let days = match params.get("days").filter(|v| !v.is_null()) {
            Some(v) => v
                .as_u64()
                .ok_or_else(|| FabError::bad_request("days is a whole number"))?,
            None => ctx.config.gc_keep_days,
        };
        let mut guard = ctx.lock_store()?;
        ctx.policy
            .authorize(guard.as_ref(), actor, "node.gc", None, None)?;
        let preview = ctx
            .engine
            .preview_node_gc(guard.as_ref(), host, dry, params)?;
        if dry {
            let node = guard
                .snapshot()
                .nodes
                .get(host)
                .cloned()
                .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
            let mut caps = ctx.node_gc.policy().caps(&node);
            caps.overflow_keep_mb = ctx.node_gc.overflow_keep_mb(guard.snapshot(), &node, crate::now_ms());
            ctx.node_gc.sync_live_host(guard.snapshot(), host);
            drop(guard);
            // What a pass would take is the node's to say, by the pass itself: the same script there, asked and not acting.
            let would = if Self::node_executor(&node) == "local" || !ctx.node_runner.is_remote_enabled() {
                Err("this node is not reached over ssh".to_owned())
            } else if ctx.node_gc.is_asleep(Self::node_executor(&node), &node, &ctx.node_power.map(|p| p.asleep_nodes()).unwrap_or_default()) {
                Err(format!("{host} is asleep; fab wake {host} first"))
            } else {
                ctx.node_gc.dry_lines(ctx.node_runner, host, days, caps)
            };
            let mut report = format!("== fab gc (keep last {days}d) on {host} ==\n");
            if let Some(note) = preview.get("preview_note").and_then(Value::as_str) {
                report.push_str(note);
                report.push('\n');
            }
            let (mut inventory, classes) = match would {
                Ok(lines) => (lines, Vec::new()),
                Err(why) => (vec![format!("inventory: UNKNOWN, no worker-owned run inventory ({why}); run fabd gc-classes --dry --root NODE_ROOT on the node")],
                    vec!["classes: UNKNOWN, no worker-owned class inventory; run fabd gc-classes --dry on the node".to_owned()]),
            };
            if classes.is_empty() && !crate::cold_outputs::cold_volumes_from_node(&node).is_empty() {
                inventory.push("cold outputs: UNKNOWN; a real pass also moves received job output to a cold volume and removes what is past its days there, and this list leaves both out".to_owned());
            }
            // What the node's last real pass did (node-gc.json): a dry zero was read as "no gc runs there".
            let last = ctx.node_gc.state_for(Self::node_executor(&node), host);
            let last_pass = match last.get("last_gc_at").and_then(Value::as_i64) {
                Some(at) => format!("last pass (not this dry run): at {at}: {}; {}",
                    last.get("last_gc_line").and_then(Value::as_str).unwrap_or("no summary"),
                    last.get("last_gc_target").and_then(Value::as_str).unwrap_or("target-cap: no line")),
                None => "last pass (not this dry run): none recorded for this node".to_owned(),
            };
            for line in inventory.iter().chain(&classes).chain([&last_pass]) {
                report.push_str(line);
                report.push('\n');
            }
            let taken = ctx.node_gc.taken_lines(host, i64::try_from(crate::now_ms() / 1000).unwrap_or(0));
            if !taken.is_empty() {
                // The whole of it buried the inventory: 6 lines on top of 5,997.
                let from = taken.len().saturating_sub(20);
                let rest = if from > 0 { format!("; the {from} before them: {}", ctx.node_gc.taken_path().display()) } else { String::new() };
                report.push_str(&format!("what its passes took or moved in the last 7 days, the newest {} of {}, oldest first{rest}:\n", taken.len() - from, taken.len()));
                for line in &taken[from..] { report.push_str(line); report.push('\n'); }
            }
            report.push_str("gc-sum: freed_bytes=0\n");
            return Ok(json!({
                "host": host,
                "node": host,
                "dry": true,
                "days": days,
                "gc_runs": node.gc_runs,
                "report": report,
                "exit_code": 0,
                "old_logs": Value::Null,
                "stale_out": Value::Null,
                "held_live_logs": Value::Null,
                "held_gate_logs": Value::Null,
                "held_live_out": Value::Null,
                "held_gate_out": Value::Null,
                "orphan_hot": Value::Null,
                "orphan_hot_bytes": Value::Null,
                "held_unread_hot": Value::Null,
                "inventory_lines": inventory,
                "class_lines": classes,
                "class_would_delete": Value::Null,
                "gc_preview": preview,
            }));
        }
        let (executor, excluded, caps, node) = {
            let node = guard
                .snapshot()
                .nodes
                .get(host)
                .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
            let exec = Self::node_executor(node).to_owned();
            let mut caps = ctx.node_gc.policy().caps(node);
            caps.overflow_keep_mb = ctx.node_gc.overflow_keep_mb(guard.snapshot(), node, crate::now_ms());
            ctx.node_gc.sync_live_host(guard.snapshot(), host);
            let excl = node
                .extra
                .get("excluded")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || ctx.node_gc.policy().exclude_hosts.contains(host);
            (exec, excl, caps, node.clone())
        };
        if executor != "local" && !excluded && ctx.node_runner.is_remote_enabled() {
            drop(guard);
            let asleep = ctx.node_power.map(|p| p.asleep_nodes()).unwrap_or_default();
            if ctx.node_gc.is_asleep(&executor, &node, &asleep) {
                return Err(FabError::new(crate::ErrorCode::Conflict, format!("{host} is asleep: no gc ran; fab wake {host} first")));
            }
            let started_ms = crate::now_ms();
            let (report, exit_code) =
                ctx.node_gc.run_manual_gc(ctx.node_runner, &executor, host, days, caps)?;
            let offload = crate::cold_outputs::offload_node_outputs(
                ctx.node_runner,
                ctx.store,
                host,
                ctx.node_gc.policy(),
                &asleep,
                artifact_stream_max_bytes(ctx.config),
            );
            let cold_reap = crate::cold_outputs::reap_node_cold_outputs(ctx.node_runner, &node, ctx.node_gc.policy());
            for err in offload.errors.iter().chain(cold_reap.errors.iter()) {
                eprintln!("fabd: node.gc cold outputs on {host}: {err}");
            }
            let ended_ms = crate::now_ms();
            let mut guard = ctx.lock_store()?;
            let node = guard
                .snapshot_mut()
                .nodes
                .get_mut(host)
                .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
            node.gc_runs = node.gc_runs.saturating_add(1);
            node.extra.insert("gc_started_ms".to_owned(), json!(started_ms));
            node.extra.insert("gc_ended_ms".to_owned(), json!(ended_ms));
            let runs = node.gc_runs;
            guard.commit()?;
            return Ok(json!({
                "host": host,
                "node": host,
                "dry": false,
                "days": days,
                "gc_runs": runs,
                "report": report,
                "exit_code": exit_code,
                "gc_preview": preview,
                "cold_offloaded": offload.offloaded,
                "cold_retired": offload.retired,
                "cold_waiting": offload.waiting,
                "cold_reaped": cold_reap.reaped,
                "cold_offload_errors": offload.errors,
                "cold_reap_errors": cold_reap.errors,
            }));
        }
        let node = guard
            .snapshot_mut()
            .nodes
            .get_mut(host)
            .ok_or_else(|| FabError::not_found(format!("node '{host}' not found")))?;
        node.gc_runs = node.gc_runs.saturating_add(1);
        // A gc pass may sweep any unleased warm slot: no slot reading on this node from before now nets a scratch need
        // (JobEngine::scratch_by_host). This pass ends as it returns.
        let at = crate::now_ms();
        node.extra.insert("gc_started_ms".to_owned(), json!(at));
        node.extra.insert("gc_ended_ms".to_owned(), json!(at));
        let runs = node.gc_runs;
        guard.commit()?;
        if executor != "local" {
            let _ = ctx.node_gc.record_gc_pass(
                &executor,
                host,
                i64::try_from(at / 1000).unwrap_or(0),
                "manual",
                "",
                0,
                None,
            );
        }
        Ok(json!({ "host": host, "dry": false, "gc_runs": runs, "gc_preview": preview }))
    }

    fn power_node_arg<'p>(ctx: &RpcContext<'_>, actor: &str, params: &'p Value) -> Result<(Option<&'p str>, &'p str), FabError> {
        {
            let guard = ctx.lock_store()?;
            ctx.policy.authorize(guard.as_ref(), actor, "node.power", None, None)?;
        }
        let executor = match params.get("executor") {
            None | Some(Value::Null) => None,
            Some(Value::String(e)) if !e.is_empty() => Some(e.as_str()),
            Some(_) => return Err(FabError::new(crate::ErrorCode::Invalid, "executor and node")),
        };
        let node = params
            .get("node")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
            .ok_or_else(|| FabError::new(crate::ErrorCode::Invalid, "executor and node"))?;
        Ok((executor, node))
    }

    fn op_node_power(ctx: &RpcContext<'_>, actor: &str, params: &Value, mode: &str) -> Result<Value, FabError> {
        let (executor, node) = Self::power_node_arg(ctx, actor, params)?;
        let no_poweroff = match params.get("no_poweroff") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) if !*b || mode == "down" => *b,
            Some(_) => return Err(crate::node_lifecycle::power_unsafe("no_poweroff is a boolean for planned down only")),
        };
        let verb = match mode {
            "sleep" => crate::node_power::PowerVerb::Sleep,
            "down" => crate::node_power::PowerVerb::Down { no_poweroff },
            _ => crate::node_power::PowerVerb::Up,
        };
        let power = ctx.node_power.ok_or_else(|| {
            crate::node_lifecycle::power_unsafe("power operator binding is absent or does not match the authenticated caller")
        })?;
        power.operate(actor, executor, node, verb, params)
    }

    fn op_node_wake(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let (executor, node) = Self::power_node_arg(ctx, actor, params)?;
        let power = ctx
            .node_power
            .ok_or_else(|| FabError::not_found(format!("{node}: no executor names a power binding to wake it with")))?;
        power.wake_now(executor, node)
    }

    fn op_node_want(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        use crate::node_lifecycle::{record_want, sanitize_want_label, withdraw_want, WantError};
        let guard = ctx.lock_store()?;
        ctx.policy.ensure_node_operator(guard.as_ref(), actor)?;
        if let Some(host) = params.get("host").and_then(Value::as_str) {
            if !guard.snapshot().nodes.contains_key(host) {
                return Err(FabError::not_found(format!("node '{host}' not found")));
            }
        }
        if let Some(label) = params.get("label") {
            let label = label.as_str().ok_or_else(|| FabError::bad_request("fab want: label must be a string"))?;
            let cores = params.get("cores").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| FabError::bad_request("fab want: cores must be a nonnegative whole number"))?;
            let dir = ctx.config.data_dir.join("demand");
            let now_s = (now_ms() / 1000) as i64;
            let ttl_s = ctx.config.node_lifecycle.demand_ttl_s;
            let error = |e: WantError| match e {
                WantError::BadWant(msg) => FabError::bad_request(msg),
                _ => FabError::internal(e.to_string()),
            };
            // Inventory, not probe success, decides whether a label holds cores. Other labels
            // still feed the normal autowake census. Publish only after the file change succeeds.
            let host = guard.snapshot().nodes.get(&sanitize_want_label(label)).map(|n| n.host.clone());
            // The file is written and flushed with the store lock let go; wants still take effect in the order of their files.
            drop(guard);
            static ONE_WANT_AT_A_TIME: Mutex<()> = Mutex::new(());
            let _turn = ONE_WANT_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
            let (waiting, withdrew) = if cores == 0 {
                (0, withdraw_want(&dir, label).map_err(error)?)
            } else {
                (record_want(&dir, label, cores, now_s, ttl_s).map_err(error)?.waiting_s, false)
            };
            ctx.engine.note_want(label, cores, now_s);
            let reply = json!({ "label": label, "host": host, "cores": cores, "waiting": waiting, "ttl_s": ttl_s, "withdrew": withdrew });
            ctx.engine.ring_dispatch();
            return Ok(reply);
        }
        // An unlabeled operator query lists wake candidates without making a demand.
        let cores = params.get("cores").and_then(Value::as_u64).unwrap_or(1) as u32;
        let sleeping: Vec<String> = guard
            .snapshot()
            .nodes
            .values()
            .filter(|n| n.status == NodeStatus::Sleeping)
            .map(|n| n.host.clone())
            .collect();
        Ok(json!({ "requested_cores": cores, "wake_candidates": sleeping }))
    }

    fn op_node_maintenance(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let host = req_str_any(params, &["host", "node"])?;
        if let Some(action_val) = params.get("action").filter(|v| !v.is_null()) {
            let action = action_val.as_str().ok_or_else(|| {
                FabError::bad_request(
                    "maintenance action is share, ask, record, deny, sync or started",
                )
            })?;
            return Self::op_node_maintenance_action(ctx, actor, host, action, params);
        }
        let enabled = params
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        {
            let guard = ctx.lock_store()?;
            ctx.policy
                .authorize(guard.as_ref(), actor, "node.maintenance", None, None)?;
        }
        let mut res = ctx.engine.set_maintenance(host, enabled, reason)?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("ok".to_owned(), Value::Bool(true));
            obj.entry("node".to_owned()).or_insert_with(|| json!(host));
        }
        Ok(res)
    }

    fn op_node_maintenance_action(
        ctx: &RpcContext<'_>,
        actor: &str,
        host: &str,
        action: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        if !matches!(action, "share" | "ask" | "record" | "deny" | "sync" | "started") {
            return Err(FabError::bad_request(
                "maintenance action is share, ask, record, deny, sync or started",
            ));
        }
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_credential_stands(guard.as_ref(), actor)?;
        if !guard.snapshot().nodes.contains_key(host) {
            return Err(FabError::not_found(format!("node '{host}' not found")));
        }
        let is_operator = ctx.policy.ensure_node_operator(guard.as_ref(), actor).is_ok()
            || ctx
                .policy
                .authorize(guard.as_ref(), actor, "node.maintenance", None, None)
                .is_ok();
        let now = now_ms();
        let now_s = (now / 1000) as i64;
        let active = guard
            .snapshot()
            .node_holds
            .get(host)
            .filter(|h| h.expires_ms.is_none_or(|e| e > now))
            .cloned();
        if action == "sync" {
            if !is_operator {
                return Err(FabError::forbidden("node.maintenance sync requires operator"));
            }
            let until = active.as_ref().and_then(|h| h.expires_ms).map(|e| e / 1000);
            let held = active.is_some();
            drop(guard);
            ctx.engine.ring_dispatch();
            return Ok(json!({
                "ok": true,
                "host": host,
                "node": host,
                "action": "sync",
                "held": held,
                "until": until,
                "authority": "node_holds",
            }));
        }
        let Some(mut hold) = active else {
            if matches!(action, "ask" | "deny") {
                return Ok(json!({
                    "ok": true,
                    "host": host,
                    "node": host,
                    "action": action,
                    "held": false,
                    "holders": [],
                }));
            }
            return Err(FabError::not_found("node has no active maintenance window"));
        };
        let raw_reason = if hold.extra.get("book").is_none_or(Value::is_null) {
            if hold.reason.starts_with(crate::node_lifecycle::MAINT_HOLD_PREFIX) {
                Some(hold.reason.clone())
            } else {
                hold.extra
                    .get("prior_reason")
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with(crate::node_lifecycle::MAINT_HOLD_PREFIX))
                    .map(str::to_owned)
            }
        } else {
            None
        };
        let Some((raw_reason, mut doc)) = raw_reason
            .and_then(|raw| crate::node_lifecycle::parse_maint_metadata(&raw).map(|doc| (raw, doc)))
        else {
            return Err(FabError::with_details(
                crate::ErrorCode::Conflict,
                "this window has no authenticated maintenance holders; its operator resets it through fab maint",
                json!({ "error_kind": "UNKNOWN_HOLDER", "host": host, "node": host }),
            ));
        };
        const HOLD_NO_END_S: i64 = 253_402_300_799;
        let until_s = hold.expires_ms.map_or(HOLD_NO_END_S, |e| (e / 1000) as i64);
        let mut live_holders: BTreeMap<String, crate::node_lifecycle::MaintHolder> = doc
            .holders
            .iter()
            .filter(|(_, h)| h.until > now_s)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let own = live_holders.contains_key(actor);
        let format_holders = |holders: &BTreeMap<String, crate::node_lifecycle::MaintHolder>| -> Vec<Value> {
            holders
                .iter()
                .map(|(pid, h)| {
                    let mut row = serde_json::to_value(h).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("principal".to_owned(), json!(pid));
                    }
                    row
                })
                .collect()
        };
        match action {
            "ask" => {
                let tok = crate::node_lifecycle::hold_token(until_s, &raw_reason);
                return Ok(json!({
                    "ok": true,
                    "held": true,
                    "host": host,
                    "node": host,
                    "action": "ask",
                    "token": tok,
                    "already_holder": own,
                    "requester": actor,
                    "holders": format_holders(&live_holders),
                }));
            }
            "record" => {
                if own {
                    return Err(FabError::bad_request("a holder does not ask itself"));
                }
                let tok = params.get("token").and_then(Value::as_str).unwrap_or("");
                if tok != crate::node_lifecycle::hold_token(until_s, &raw_reason) {
                    return Err(FabError::with_details(
                        crate::ErrorCode::Conflict,
                        "the maintenance window changed while holders were being asked; no ask recorded",
                        json!({ "error_kind": "HOLD_CHANGED", "host": host, "node": host }),
                    ));
                }
                let Some(reached_arr) = params.get("reached").and_then(Value::as_array) else {
                    return Err(FabError::bad_request(
                        "an ask needs at least one reached live holder",
                    ));
                };
                let mut reached_set = BTreeSet::new();
                for item in reached_arr {
                    let Some(pid) = item.as_str() else {
                        return Err(FabError::bad_request(
                            "an ask needs at least one reached live holder",
                        ));
                    };
                    if !live_holders.contains_key(pid) {
                        return Err(FabError::bad_request(
                            "an ask needs at least one reached live holder",
                        ));
                    }
                    reached_set.insert(pid.to_owned());
                }
                if reached_set.is_empty() {
                    return Err(FabError::bad_request(
                        "an ask needs at least one reached live holder",
                    ));
                }
                doc.asks.insert(
                    actor.to_owned(),
                    crate::node_lifecycle::MaintAsk {
                        at: now_s,
                        reached: reached_set.into_iter().collect(),
                        state: "asked".to_owned(),
                        denied_at: None,
                        denied_by: None,
                    },
                );
            }
            "started" => {
                if !own && !is_operator {
                    return Err(FabError::forbidden(
                        "only a live authenticated holder or a node operator marks this window started",
                    ));
                }
                if doc.started.is_none() {
                    doc.started = Some(now_s);
                }
            }
            "share" => {
                if !own {
                    return Err(FabError::forbidden(
                        "only a live authenticated holder may share or deny this window",
                    ));
                }
                let target = req_str(params, "target")?;
                let target_active = guard
                    .snapshot()
                    .principals
                    .get(target)
                    .is_some_and(|p| p.active);
                if !target_active {
                    return Err(FabError::not_found(
                        "target must name one enrolled principal in this fleet",
                    ));
                }
                let max_hours = ctx.config.book_max_hours.max(1) as f64;
                let new_until_s = match params.get("hours").filter(|v| !v.is_null()) {
                    Some(v) => {
                        let Some(h) = v
                            .as_f64()
                            .filter(|h| h.is_finite() && *h > 0.0 && *h <= max_hours)
                        else {
                            return Err(FabError::bad_request(
                                "share hours must be positive and within node.book_max_hours",
                            ));
                        };
                        now_s.saturating_add((h * 3600.0) as i64)
                    }
                    None => until_s,
                };
                live_holders.insert(
                    target.to_owned(),
                    crate::node_lifecycle::MaintHolder {
                        name: target.to_owned(),
                        until: new_until_s,
                        execution: None,
                        generation: None,
                    },
                );
                doc.holders.clone_from(&live_holders);
                if new_until_s > until_s && new_until_s > 0 {
                    hold.expires_ms = Some((new_until_s as u64).saturating_mul(1000));
                }
            }
            "deny" => {
                if !own {
                    return Err(FabError::forbidden(
                        "only a live authenticated holder may share or deny this window",
                    ));
                }
                let target = req_str(params, "target")?;
                let ask = doc
                    .asks
                    .get_mut(target)
                    .filter(|a| a.state == "asked")
                    .ok_or_else(|| {
                        FabError::not_found("target has no recorded ask for this window")
                    })?;
                ask.state = "denied".to_owned();
                ask.denied_at = Some(now_s);
                ask.denied_by = Some(actor.to_owned());
            }
            _ => unreachable!(),
        }
        let encoded = format!(
            "{}{}",
            crate::node_lifecycle::MAINT_HOLD_PREFIX,
            serde_json::to_string(&doc)?
        );
        hold.reason = encoded.clone();
        hold.extra.insert("prior_reason".to_owned(), json!(encoded));
        guard.snapshot_mut().node_holds.insert(host.to_owned(), hold);
        guard.commit()?;
        Ok(json!({
            "ok": true,
            "held": true,
            "host": host,
            "node": host,
            "action": action,
            "recorded": true,
            "holders": format_holders(&live_holders),
        }))
    }

    fn attach_job_artifacts_tar(
        ctx: &RpcContext<'_>,
        actor: &str,
        mut result: Value,
    ) -> Result<(Value, Option<Vec<u8>>), FabError> {
        let Some(job_id) = result.get("job_id").and_then(Value::as_str).map(str::to_owned) else {
            return Ok((result, None));
        };
        if job_id.is_empty()
            || job_id == "."
            || job_id == ".."
            || job_id.contains(['/', '\\', '\0'])
        {
            return Err(FabError::bad_request("invalid job_id for artifacts"));
        }
        let job = {
            let guard = ctx.lock_store()?;
            match guard.snapshot().jobs.get(&job_id) {
                Some(job) => Some(job.clone()),
                None => guard.job_beyond_snapshot(&job_id)?.and_then(|mut b| b.jobs.remove(&job_id)),
            }
        };
        let host = job.as_ref().and_then(|j| j.assigned_host.as_deref());
        let terminal = job.as_ref().is_some_and(|j| j.state.is_terminal());
        let asked = job.as_ref().map_or(&[][..], |j| &j.artifacts[..]);
        let one = result.get("file").and_then(Value::as_str).map(str::to_owned);
        // Any job this fabd knows: one of its own machine too ended as a "delivery cut or damaged" when it had no files.
        let needs_delivery = job.is_some();
        // Before the local directory is read: until the job ends it holds an earlier attempt's files, or a part of this one's.
        if needs_delivery && !terminal {
            return Err(FabError::new(crate::ErrorCode::NotFinished, format!(
                "artifacts are read after a job ends, and {job_id} has not ended. What it printed so far: fab job log {job_id} --offset 0. Its files: fab job wait {job_id}, then this call again"
            )));
        }
        let art_dir = ctx.config.data_dir.join("artifacts").join(&job_id);
        let has_local_dir = match std::fs::symlink_metadata(&art_dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(FabError::internal(format!(
                    "artifact directory unreadable: {e}"
                )))
            }
            Ok(meta) if !meta.file_type().is_dir() => {
                return Err(FabError::internal(
                    "artifact directory is not a plain directory",
                ))
            }
            Ok(_) => true,
        };
        let max_bytes = artifact_stream_max_bytes(ctx.config);
        if has_local_dir {
            let mut entries: Vec<(String, u32, Vec<u8>)> = Vec::new();
            let mut total_bytes: usize = 0;
            let manifest_path = art_dir.join(".fabd-artifacts.json");
            let mut local_ready = true;
            match std::fs::symlink_metadata(&manifest_path) {
                Ok(meta) if meta.file_type().is_file() => {
                    let raw_manifest = fleetd_infra::fs::read_regular(&manifest_path)
                        .map_err(|e| FabError::internal(format!("artifact manifest unreadable: {e}")))?;
                    total_bytes = total_bytes.saturating_add(raw_manifest.len());
                    if total_bytes > max_bytes {
                        return Err(FabError::bad_request(
                            "artifact stream exceeds max_artifact_bytes",
                        ));
                    }
                    if let Some(file) = one.as_deref() { manifest_entry(&raw_manifest, file)?; }
                    entries.push(("./.fabd-artifacts.json".to_owned(), 0o644, raw_manifest));
                    let tree_dir = art_dir.join("tree");
                    match std::fs::symlink_metadata(&tree_dir) {
                        Ok(tm) if tm.file_type().is_dir() => {
                            if let Some(file) = one.as_deref() {
                                entries.push(read_artifact_file(&tree_dir, file, &mut total_bytes, max_bytes)?);
                            } else {
                                collect_artifact_files(&tree_dir, "./tree", &mut entries, &mut total_bytes, max_bytes)?;
                            }
                        }
                        Ok(_) => {
                            return Err(FabError::internal(
                                "artifact tree is not a plain directory",
                            ))
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(FabError::internal(format!(
                                "artifact tree unreadable: {e}"
                            )))
                        }
                    }
                }
                Ok(_) => {
                    return Err(FabError::internal(
                        "artifact manifest is not a regular file",
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let mut raw_files: Vec<(String, u32, Vec<u8>)> = Vec::new();
                    collect_artifact_files(&art_dir, "", &mut raw_files, &mut total_bytes, max_bytes)?;
                    if raw_files.is_empty() {
                        local_ready = false;
                    } else {
                        let mut files_map = BTreeMap::new();
                        for (rel, _, bytes) in &raw_files {
                            files_map.insert(rel.clone(), Value::String(sha256_hex(bytes)));
                        }
                        // No collection wrote a manifest here (a job stopped as silent keeps only its process list), so what
                        // the job was asked for and is not among the files is named, as a collection names it.
                        let failed: BTreeMap<&str, &str> = asked.iter()
                            .filter(|a| !raw_files.iter().any(|(rel, _, _)| rel.strip_prefix(a.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('/'))))
                            .map(|a| (a.as_str(), "not collected")).collect();
                        let manifest_bytes = serde_json::to_vec(&json!({ "files": files_map, "failed": failed }))?;
                        entries.push(("./.fabd-artifacts.json".to_owned(), 0o644, manifest_bytes));
                        if let Some(file) = one.as_deref() { manifest_entry(&entries[0].2, file)?; }
                        for (rel, mode, bytes) in raw_files.into_iter().filter(|(rel, ..)| one.as_ref().is_none_or(|f| f == rel)) {
                            entries.push((format!("./tree/{rel}"), mode, bytes));
                        }
                    }
                }
                Err(e) => {
                    return Err(FabError::internal(format!(
                        "artifact manifest stat failed: {e}"
                    )))
                }
            }
            if local_ready {
                let tar_bytes = build_ustar_archive(&entries, max_bytes)?;
                if let Some(obj) = result.as_object_mut() {
                    obj.insert("stream".to_owned(), json!("tar"));
                }
                return Ok((result, Some(tar_bytes)));
            }
        }
        if terminal {
            if let Some(job_ref) = job.as_ref() {
                let places = crate::cold_outputs::artifact_places(job_ref);
                let mut last_err = None;
                for place in &places {
                    let fetch = |only| ctx.engine.fetch_artifacts_tar_at(&place.host, &place.key, place.root.as_deref(), only, max_bytes);
                    let fetched = match one.as_deref() {
                        None => fetch(None),
                        // The manifest is read first, alone: only a path it holds is ever named to the node.
                        Some(file) => match fetch(Some("")) {
                            Ok(Some(tar)) => {
                                let manifest = crate::cold_outputs::first_tar_entry(&tar)?;
                                if place.manifest_sha256.as_deref().is_some_and(|want| want != sha256_hex(manifest)) {
                                    last_err = Some(FabError::bad_request("tar manifest sha256 does not match source manifest"));
                                    continue;
                                }
                                manifest_entry(manifest, file)?;
                                fetch(Some(file))
                            }
                            other => other,
                        },
                    };
                    match fetched {
                        Ok(Some(tar_bytes)) => {
                            // Of one file the manifest was checked above, and the receiver checks the file against it.
                            if let Some(expected_sha) = place.manifest_sha256.as_deref().filter(|_| one.is_none()) {
                                match crate::cold_outputs::verify_tar_against_manifest(
                                    &tar_bytes,
                                    expected_sha,
                                    &job_ref.job_id,
                                    &place.key,
                                ) {
                                    Ok(verified) => {
                                        if let Some(expected_meta) = place.tree_meta_sha256.as_deref() {
                                            if verified.tree_meta != expected_meta {
                                                last_err = Some(FabError::bad_request(
                                                    "tar tree metadata does not match verified replica",
                                                ));
                                                continue;
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        last_err = Some(e);
                                        continue;
                                    }
                                }
                            }
                            if let Some(obj) = result.as_object_mut() {
                                obj.insert("stream".to_owned(), json!("tar"));
                                // The receiver is asked for a receipt only while a rule reads it.
                                if crate::node_gc::out_marks_wanted(ctx.config) && job_ref.submitted_by == actor && one.is_none() {
                                    obj.insert("confirm".to_owned(), json!(true));
                                }
                            }
                            return Ok((result, Some(tar_bytes)));
                        }
                        Ok(None) => {}
                        Err(e) => last_err = Some(e),
                    }
                }
                // Files on a box that is off on purpose are away with it, not lost: say so and until when.
                let away = ctx.store.lock().ok().and_then(|g| {
                    let snap = g.snapshot();
                    places.iter().find_map(|p| {
                        let node = snap.nodes.get(&p.host)?;
                        let (off, _) = crate::node_power::off_on_purpose(snap, node, crate::now_ms())?;
                        Some(format!("{} holds this job's files and is {off}", p.host))
                    })
                });
                if let Some(away) = away {
                    return Err(FabError::new(crate::ErrorCode::NoArtifacts, away));
                }
                if let Some(e) = last_err {
                    return Err(e);
                }
            }
        }
        // Ended before any node had it, as a job cancelled while it waited: no file was ever made, asked for or not.
        if terminal && host.is_none() && job.as_ref().is_some_and(|j| j.attempt_seq() == 0) {
            return Err(FabError::new(
                crate::ErrorCode::NoArtifacts,
                "this job never started, so it made no files: it ended while it still waited for a node",
            ));
        }
        if needs_delivery {
            let node = host.unwrap_or("node");
            let why = if asked.is_empty() {
                format!(
                    "it named no --artifact PATH when it started, so no result file was collected; result files come back only when the submitting command names them with --artifact PATH ({})",
                    crate::engine::ARTIFACT_LITERAL_WAY
                )
            } else {
                let asked_s = asked.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
                format!(
                    "it was asked for {asked_s}, and neither {node} nor this fabd holds a copy now (a finished job's files go with node.gc_keep_days); run it again with --artifact to bring them back"
                )
            };
            return Err(FabError::new(
                crate::ErrorCode::NoArtifacts,
                format!("{node} holds none for this job: {why}"),
            ));
        }
        Ok((result, None))
    }

    /// `fab maint reboot` (crate::node_reboot): each box's restart state, a restart asked for by hand, or its cancel.
    fn op_node_reboot(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let host = params.get("host").or_else(|| params.get("node")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let action = params.get("action").and_then(Value::as_str).unwrap_or(if host.is_some() { "request" } else { "status" });
        {
            let guard = ctx.lock_store()?;
            ctx.policy.authorize(guard.as_ref(), actor, if action == "status" { "status.read" } else { "node.power" }, None, None)?;
        }
        let owner = ctx.node_reboot.ok_or_else(|| FabError::new(crate::ErrorCode::Unavailable, "this fabd places no work, so it restarts no box"))?;
        owner.op(actor, action, host, params)
    }

    // -----------------------------------------------------------------------
    // Grants & Domain Admin
    // -----------------------------------------------------------------------

    /// `grant` in force: the one already there that gives the same right, else this one, added. Two of them would be one
    /// right that revoking either left standing. A legacy shared grant cannot stand for an admin grant.
    fn hold_grant(snap: &mut crate::store::StoreSnapshot, grant: Grant) -> Grant {
        let same = |g: &&Grant| !g.revoked && g.principal == grant.principal && g.capability == grant.capability && g.project == grant.project
            && g.repo == grant.repo && !g.shared;
        if let Some(held) = snap.grants.iter().find(same) { return held.clone(); }
        snap.grants.push(grant.clone());
        grant
    }

    /// What `name` gave on its own word ends with it: the rights it shared and the rooms it shared. Nobody but the one who
    /// shared a room can take it back, and the name may be another's next. A right an admin added is the project's and stays.
    fn end_given(snap: &mut crate::store::StoreSnapshot, name: &str) {
        snap.grants.iter_mut().filter(|g| g.shared && g.granted_by == name).for_each(|g| g.revoked = true);
        snap.end_room_grants(|g| g.granted_by == name);
    }

    fn op_domain_admin_set(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
        enabled: bool,
    ) -> Result<Value, FabError> {
        let target = req_str(params, "principal")?;
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if enabled { guard.snapshot().enrolled(target)?; } else { guard.snapshot().another_admin_than(target)?; }
        let p = guard
            .snapshot_mut()
            .principals
            .get_mut(target)
            .ok_or_else(|| FabError::not_found(format!("principal '{target}' not found")))?;
        p.domain_admin = enabled;
        guard.commit()?;
        Ok(json!({ "principal": target, "domain_admin": enabled }))
    }

    fn op_principal_add(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let name = req_str_any(params, &["principal", "name"])?;
        let domain_admin = params
            .get("domain_admin")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pub_key = params
            .get("public_key_hex")
            .or_else(|| params.get("public_key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if guard.get_principal(name).is_some() {
            return Err(FabError::bad_request("principal already exists"));
        }
        let initial_key = pub_key
            .map(|pk| -> Result<PrincipalKey, FabError> {
                Ok(PrincipalKey {
                    key_id: format!("key_{}", hex_encode(&random_bytes::<6>()?)),
                    public_key_hex: pk.trim().to_owned(),
                    revoked: false,
                    added_ms: now_ms(),
                    extra: BTreeMap::new(),
                })
            })
            .transpose()?;
        if let Some(pk) = pub_key {
            if crate::door_bridge::clean_public_key_for_sshd(pk).is_none() {
                return Err(FabError::bad_request(
                    "invalid SSH public key: expected 'ssh-ed25519 <base64>' or 64-char hex ed25519 key",
                ));
            }
        }
        let fleet = params
            .get("fleet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.config.domain_id);
        let mut extra = BTreeMap::new();
        extra.insert("fleet".to_owned(), json!(fleet));
        extra.insert("fleet_name".to_owned(), json!(name));
        let principal = Principal {
            name: name.to_owned(),
            domain_admin,
            active: true,
            keys: Vec::new(),
            tokens: Vec::new(),
            created_ms: now_ms(),
            extra,
        };
        guard
            .snapshot_mut()
            .principals
            .insert(name.to_owned(), principal);
        if let Some(key) = initial_key {
            if let Err(err) = guard.snapshot_mut().bind_signing_key(name, key) {
                guard.snapshot_mut().principals.remove(name);
                return Err(err);
            }
        }
        let committed = guard
            .snapshot()
            .principals
            .get(name)
            .cloned()
            .ok_or_else(|| FabError::internal("inserted principal missing"))?;
        guard.commit()?;
        if let Err(err) = ctx.sync_gateway_keys(guard.snapshot()) {
            eprintln!("fabd: sync_gateway_keys failed: {err}");
            return Err(err);
        }
        Ok(json!({
            "principal": name,
            "name": name,
            "fleet": fleet,
            "principal_record": committed,
        }))
    }

    fn op_principal_delete(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let name = req_str(params, "principal")?;
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if guard.get_principal(name).is_some_and(|p| p.domain_admin) {
            return Err(FabError::bad_request(format!("INVALID: a domain admin stays ({name})")));
        }
        let snap = guard.snapshot_mut();
        let removed = snap.principals.remove(name).is_some();
        // Its grants go with it, as the database drops them: one added again under the name starts with none.
        snap.grants.retain(|g| g.principal != name);
        snap.end_room_grants(|g| g.grantee == name || g.consumer == name);
        Self::end_given(snap, name);
        guard.commit()?;
        if removed {
            if let Err(err) = ctx.sync_gateway_keys(guard.snapshot()) {
                eprintln!("fabd: sync_gateway_keys failed: {err}");
                return Err(err);
            }
        }
        Ok(json!({ "principal": name, "deleted": removed }))
    }

    fn op_key_add(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let target = req_str(params, "principal")?;
        let public_key_hex = req_str_any(params, &["public_key_hex", "public_key"])?;
        if crate::door_bridge::clean_public_key_for_sshd(public_key_hex).is_none() {
            return Err(FabError::bad_request(
                "invalid SSH public key: expected 'ssh-ed25519 <base64>' or 64-char hex ed25519 key",
            ));
        }
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        let key = PrincipalKey {
            key_id: format!("key_{}", hex_encode(&random_bytes::<6>()?)),
            public_key_hex: public_key_hex.trim().to_owned(),
            revoked: false,
            added_ms: now_ms(),
            extra: BTreeMap::new(),
        };
        guard.snapshot_mut().bind_signing_key(target, key.clone())?;
        guard.commit()?;
        if let Err(err) = ctx.sync_gateway_keys(guard.snapshot()) {
            eprintln!("fabd: sync_gateway_keys failed: {err}");
            return Err(err);
        }
        Ok(json!({ "principal": target, "key": key }))
    }

    fn op_token_add(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let target = req_str(params, "principal")?;
        let token_sha256 = if let Some(hash) = params.get("token_sha256").and_then(Value::as_str) {
            if hash.is_empty() {
                return Err(FabError::bad_request("empty 'token_sha256'"));
            }
            hash.to_owned()
        } else {
            let raw = req_str(params, "token")?;
            if raw.is_empty() {
                return Err(FabError::bad_request("empty 'token'"));
            }
            sha256_hex(raw.as_bytes())
        };
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        let token = PrincipalToken {
            token_id: format!("tok_{}", hex_encode(&random_bytes::<6>()?)),
            token_sha256,
            revoked: false,
            added_ms: now_ms(),
            extra: BTreeMap::new(),
        };
        guard.snapshot_mut().bind_bearer(target, token.clone())?;
        guard.commit()?;
        Ok(json!({ "principal": target, "token": token }))
    }

    fn op_credential_revoke(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if let Some(cred_id) = params
            .get("credential_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let mut revoked = false;
            for p in guard.snapshot_mut().principals.values_mut() {
                for k in &mut p.keys {
                    if k.key_id == cred_id && !k.revoked {
                        k.revoked = true;
                        revoked = true;
                    }
                }
                for t in &mut p.tokens {
                    if t.token_id == cred_id && !t.revoked {
                        t.revoked = true;
                        revoked = true;
                    }
                }
            }
            if revoked {
                guard.commit()?;
                if let Err(err) = ctx.sync_gateway_keys(guard.snapshot()) {
                    eprintln!("fabd: sync_gateway_keys failed: {err}");
                    return Err(err);
                }
            }
            return Ok(json!({ "credential_id": cred_id, "revoked": revoked }));
        }
        let target = req_str(params, "principal")?;
        guard.snapshot().another_admin_than(target)?;
        let p = guard
            .snapshot_mut()
            .principals
            .get_mut(target)
            .ok_or_else(|| FabError::not_found(format!("principal '{target}' not found")))?;
        p.active = false;
        p.extra.insert(crate::store::REVOKED_KEY.to_owned(), json!({"by": actor, "at_ms": now_ms()}));
        for k in &mut p.keys {
            k.revoked = true;
        }
        for t in &mut p.tokens {
            t.revoked = true;
        }
        Self::end_given(guard.snapshot_mut(), target);
        guard.commit()?;
        if let Err(err) = ctx.sync_gateway_keys(guard.snapshot()) {
            eprintln!("fabd: sync_gateway_keys failed: {err}");
            return Err(err);
        }
        Ok(json!({ "principal": target, "revoked": true }))
    }

    fn op_project_add(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let name = req_str_any(params, &["project", "name"])?;
        let desc = params.get("description").and_then(Value::as_str);
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        // An add of a project already here sets what it names and keeps the rest: its display name, which calls address it
        // by, and its config document and revision live in the row.
        let proj = guard.snapshot_mut().projects.entry(name.to_owned()).or_insert_with(|| Project {
            name: name.to_owned(), description: String::new(), created_ms: now_ms(), extra: BTreeMap::new(),
        });
        if let Some(desc) = desc { desc.clone_into(&mut proj.description); }
        let proj = proj.clone();
        guard.snapshot_mut().removed_projects.remove(name);
        guard.commit()?;
        Ok(json!({ "project": proj }))
    }

    fn op_project_delete(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let name = req_str_any(params, &["project", "name"])?;
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        let snap = guard.snapshot_mut();
        let gone = snap.projects.remove(name);
        let removed = gone.is_some();
        // The removal is kept under every name the project was called by, so no first test brings it back (not_removed).
        if let Some(p) = gone {
            let shown = p.extra.get("display_name").and_then(Value::as_str).unwrap_or(name);
            for known in [name, shown].into_iter().chain(Self::former_names(&p)) {
                snap.removed_projects.insert(known.to_owned(), json!({ "by": actor, "at_ms": now_ms() }));
            }
        }
        // The grants on it and its shared rooms go with it: one added again under the name starts with none.
        snap.grants.retain(|g| g.project.as_deref() != Some(name));
        snap.end_room_grants(|g| g.project == name);
        guard.commit()?;
        Ok(json!({ "project": name, "deleted": removed }))
    }

    fn op_repo_add(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let name = req_str_any(params, &["repo", "name"])?;
        let branch = params.get("default_branch").and_then(Value::as_str);
        // Where fabd reads this repository's main ("" forgets it): an admin's word, never a job's (project_config::repo_origin).
        let origin = params.get("origin").and_then(Value::as_str);
        if let Some(origin) = origin.filter(|o| !o.is_empty()) { crate::project_config::repo_origin(origin)?; }
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        // As op_project_add: a repo already here keeps what the add does not name.
        let repo = guard.snapshot_mut().repos.entry(format!("{project}/{name}")).or_insert_with(|| Repo {
            project: project.to_owned(), name: name.to_owned(), default_branch: "main".to_owned(), created_ms: now_ms(), extra: BTreeMap::new(),
        });
        if let Some(branch) = branch { branch.clone_into(&mut repo.default_branch); }
        match origin {
            Some("") => { repo.extra.remove(crate::project_config::REPO_ORIGIN_KEY); }
            Some(origin) => { repo.extra.insert(crate::project_config::REPO_ORIGIN_KEY.to_owned(), json!(origin)); }
            None => {}
        }
        let repo = repo.clone();
        guard.commit()?;
        Ok(json!({ "repo": repo }))
    }

    fn op_grant_add(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let principal = req_str(params, "principal")?;
        let caps: Vec<&str> = if let Some(arr) = params.get("capabilities").and_then(Value::as_array)
        {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let c = item
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| FabError::bad_request("invalid capability entry"))?;
                if c == "*" {
                    for rc in crate::policy::REPO_CAPS {
                        if !out.contains(rc) {
                            out.push(*rc);
                        }
                    }
                    continue;
                }
                if !PolicyEngine::is_known_capability(c) {
                    return Err(FabError::bad_request(format!("unknown capability '{c}'")));
                }
                out.push(c);
            }
            if out.is_empty() {
                return Err(FabError::bad_request("empty 'capabilities'"));
            }
            out
        } else {
            let capability = req_str(params, "capability")?;
            if capability == "*" {
                crate::policy::REPO_CAPS.to_vec()
            } else {
                if !PolicyEngine::is_known_capability(capability) {
                    return Err(FabError::bad_request(format!(
                        "unknown capability '{capability}'"
                    )));
                }
                vec![capability]
            }
        };
        let project = params
            .get("project")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let repos: Vec<Option<String>> =
            if let Some(arr) = params.get("repos").and_then(Value::as_array) {
                let mut list = Vec::with_capacity(arr.len());
                for item in arr {
                    let r = item
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| FabError::bad_request("invalid repo entry"))?;
                    list.push(Some(r.to_owned()));
                }
                if list.is_empty() {
                    vec![None]
                } else {
                    list
                }
            } else {
                vec![params
                    .get("repo")
                    .and_then(Value::as_str)
                    .map(str::to_owned)]
            };
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        guard.snapshot().enrolled(principal)?;
        // Job access matches the job's repository, and job.list enumerates explicit repo grants.
        // Check the entire expansion before hold_grant: even the first right in a mixed request must wait.
        if let Some(cap) = caps.iter().copied().find(|c| matches!(*c, "job.read" | "job.submit" | "job.cancel")) {
            if repos.iter().any(|r| r.as_deref().is_none_or(|name| name.trim().is_empty())) {
                return Err(FabError::bad_request(format!(
                    "'{cap}' needs a repository: set 'repo' to its id or 'repos' to a nonempty list of repository ids; a project alone does not grant job access"
                )));
            }
        }
        let mut added = Vec::with_capacity(caps.len().saturating_mul(repos.len()));
        for cap in caps {
            for repo in &repos {
                let grant = Grant {
                    id: format!("gr_{}", hex_encode(&random_bytes::<6>()?)),
                    principal: principal.to_owned(),
                    capability: cap.to_owned(),
                    project: project.clone(),
                    repo: repo.clone(),
                    granted_by: actor.to_owned(),
                    shared: false,
                    revoked: false,
                    created_ms: now_ms(),
                    extra: BTreeMap::new(),
                };
                added.push(Self::hold_grant(guard.snapshot_mut(), grant));
            }
        }
        guard.commit()?;
        if added.len() == 1 {
            Ok(json!({ "grant": added[0], "grants": added }))
        } else {
            Ok(json!({ "grants": added }))
        }
    }

    fn op_grant_revoke(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        if let Some(grant_id) = params
            .get("grant_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let grant = guard
                .snapshot_mut()
                .grants
                .iter_mut()
                .find(|g| g.id == grant_id)
                .ok_or_else(|| FabError::not_found(format!("grant '{grant_id}' not found")))?;
            grant.revoked = true;
            guard.commit()?;
            return Ok(json!({ "grant_id": grant_id, "revoked": true }));
        }
        let principal = req_str(params, "principal")?;
        let capability = params.get("capability").and_then(Value::as_str);
        let project = params.get("project").and_then(Value::as_str);
        let mut count = 0usize;
        for g in &mut guard.snapshot_mut().grants {
            if g.principal == principal
                && !g.revoked
                && capability.is_none_or(|c| g.capability == c)
                && project.is_none_or(|p| g.project.as_deref() == Some(p))
            {
                g.revoked = true;
                count += 1;
            }
        }
        if count > 0 {
            guard.commit()?;
        }
        Ok(json!({ "principal": principal, "revoked": count }))
    }

    fn op_node_hold(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let host = req_str_any(params, &["host", "node"])?;
        let hours = params.get("hours").and_then(Value::as_f64);
        let release = params
            .get("release")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || hours.is_some_and(|h| h <= 0.0);
        let prefix = params
            .get("if_reason_prefix")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let from = crate::node_drain::caller_from(params);
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_node_operator(guard.as_ref(), actor)?;
        let now = now_ms();
        // The holds a prefix names; a set with none of its own stands beside the others, a clear with none is another's.
        let named = |h: &NodeHold| prefix.is_none_or(|p| crate::node_lifecycle::display_maint_reason(&h.reason).starts_with(p));
        if let Some(pfx) = prefix.filter(|_| release) {
            let snap = guard.snapshot();
            let foreign = snap.node_holds.get(host).is_some_and(|h| crate::node_drain::live(h, now) && !named(h))
                && !snap.under_holds.get(host).is_some_and(|u| u.iter().any(named));
            if foreign {
                return Err(FabError::with_details(
                    crate::ErrorCode::Conflict,
                    format!("{host} hold is owned by another holder (reason does not match '{pfx}')"),
                    json!({ "error_kind": "HOLD_NOT_YOURS", "host": host, "node": host }),
                ));
            }
        }
        if release {
            // One clear ends one hold: the maintenance hold, else, where none is in force, a RED hold a clear with no prefix
            // (or its own) names. A desk reserve's clear never takes the RED hold beside it.
            let snap = guard.snapshot_mut();
            crate::node_drain::rise(snap, host, now);
            // With no prefix the clearer's own hold ends first: else its clear of a hold under a drain would end the drain.
            let g = ctx.config.fleet_global_dir();
            let own = |h: &NodeHold| named(h) && (prefix.is_some() || crate::seat_lineage::same_seat(g, &h.holder, actor));
            let protected = |h: &NodeHold| {
                crate::node_drain::live(h, now) && crate::node_drain::owner_tagged(h)
                    && !crate::node_drain::asked_by_setter(g, h, &from)
                    && (prefix.is_none() || !crate::node_drain::person(&from))
            };
            let own_pick = |h: &NodeHold| own(h) && !protected(h);
            let named_pick = |h: &NodeHold| named(h) && !protected(h);
            let nothing_pickable = crate::node_drain::pick(snap, host, &own_pick).is_none()
                && crate::node_drain::pick(snap, host, &named_pick).is_none();
            if nothing_pickable {
                let blocked = crate::node_drain::pick(snap, host, &own)
                    .or_else(|| crate::node_drain::pick(snap, host, &named))
                    .filter(|h| protected(h));
                if let Some(h) = blocked {
                    let reason = crate::node_lifecycle::display_maint_reason(&h.reason);
                    return Err(FabError::with_details(
                        crate::ErrorCode::Conflict,
                        format!("REFUSED: {host}'s hold '{reason}' is tagged owner: and ends early only by the seat that set it or a person; this clear names neither: run `fab maint {host} clear --if-reason-prefix '{reason}'` as the owner (the console's Nodes press does)"),
                        json!({ "error_kind": "OWNER_HOLD", "host": host, "node": host, "if_reason_prefix": reason }),
                    ));
                }
            }
            let ended = crate::node_drain::end(snap, host, own_pick, now).or_else(|| crate::node_drain::end(snap, host, named_pick, now));
            let red_named = snap.red_holds.get(host).is_some_and(|h| prefix.is_none_or(|p| h.reason.starts_with(p)));
            let red_ended = (red_named && !ended.as_ref().is_some_and(|h| crate::node_drain::live(h, now)))
                .then(|| snap.red_holds.remove(host)).flatten();
            let removed = ended.is_some() || red_ended.is_some();
            if removed {
                guard.commit()?;
                ctx.engine.note_host_freed(host);
            }
            crate::node_drain::journal(ctx.config, "clear", host, actor, &from, &ended.into_iter().chain(red_ended).collect::<Vec<_>>(), None, now);
            return Ok(json!({
                "ok": true,
                "host": host,
                "node": host,
                "until": Value::Null,
                "released": removed,
            }));
        }
        if !guard.snapshot().nodes.contains_key(host) {
            return Err(FabError::not_found(format!("node '{host}' not found")));
        }
        let reason = params
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("admin hold");
        let expires_ms = params
            .get("ttl_secs")
            .and_then(Value::as_u64)
            .map(|s| now.saturating_add(s.saturating_mul(1000)))
            .or_else(|| {
                hours
                    .filter(|h| h.is_finite() && *h > 0.0)
                    .map(|h| now.saturating_add((h * 3_600_000.0).round() as u64))
            });
        const HOLD_NO_END_S: i64 = 253_402_300_799;
        let until_s = expires_ms.map_or(HOLD_NO_END_S, |e| (e / 1000) as i64);
        let mut extra = BTreeMap::new();
        let is_verbatim_hold = reason.starts_with(crate::node_lifecycle::POWER_HOLD_PREFIX)
            || reason.starts_with("node-reboot:");
        let display_reason = if reason.starts_with(crate::node_lifecycle::MAINT_HOLD_PREFIX) {
            if crate::node_lifecycle::parse_maint_metadata(reason).is_some() {
                extra.insert("prior_reason".to_owned(), json!(reason));
                crate::node_lifecycle::display_maint_reason(reason)
            } else {
                reason.to_owned()
            }
        } else if is_verbatim_hold {
            reason.to_owned()
        } else {
            let encoded = crate::node_lifecycle::encode_maint_reason(reason, actor, actor, until_s);
            extra.insert("prior_reason".to_owned(), json!(encoded));
            reason.to_owned()
        };
        let mut hold = NodeHold {
            host: host.to_owned(),
            holder: actor.to_owned(),
            reason: display_reason,
            created_ms: now,
            expires_ms,
            extra,
        };
        let g = ctx.config.fleet_global_dir();
        crate::node_drain::record_from(g, &mut hold, &from);
        let snapshot = guard.snapshot_mut();
        let policy = crate::reserves::Policy::read(&snapshot.settings, &ctx.config.extra);
        let kind = |h: &NodeHold| crate::node_drain::strictness(h, policy.is_game_hold(h));
        let own = |h: &NodeHold| named(h) && kind(h) == kind(&hold)
            && (prefix.is_some() || (crate::seat_lineage::same_seat(g, &h.holder, actor) && crate::node_lifecycle::display_maint_reason(&h.reason) == hold.reason));
        let replaced = crate::node_drain::stand(snapshot, ctx.config, hold.clone(), own, now);
        guard.commit()?;
        crate::node_drain::journal(ctx.config, "set", host, actor, &from, replaced.as_slice(), Some(hold.reason.as_str()), now);
        let until = hold.expires_ms.map(|e| e / 1000);
        Ok(json!({
            "ok": true,
            "host": host,
            "node": host,
            "until": until,
            "hold": hold,
        }))
    }

    /// `fab node drain|maintain|status|return NODE` (crate::node_drain): the node's maintenance hold, bound to a drain
    /// generation. drain|maintain set it (a new generation each time) and answer the jobs still running there and the
    /// drain settings; status reads it; return clears it only for the generation that set it, once that generation's
    /// return canary has succeeded on the node.
    fn op_node_drain(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let node = req_str_any(params, &["node", "host"])?;
        let action = params.get("action").and_then(Value::as_str).unwrap_or("status");
        let now = now_ms();
        let mut guard = ctx.lock_store()?;
        if action != "status" {
            ctx.policy.ensure_node_operator(guard.as_ref(), actor)?;
        }
        match action {
            "drain" | "maintain" | "red-hold" => {
                let reason = params.get("reason").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or(if action == "maintain" { "maintenance (fab node maintain)" } else { "drain (fab node drain)" });
                // Old daemons reject this action rather than treating a selective request as a full drain.
                if action == "red-hold" && !reason.starts_with(crate::node_drain::RED_PREFIX) {
                    return Err(FabError::bad_request("red-hold requires a node-red: reason"));
                }
                let g = ctx.config.fleet_global_dir();
                let from = crate::node_drain::caller_from(params);
                let mut hold = crate::node_drain::drain_hold(guard.snapshot(), ctx.config, node, actor, reason, action == "maintain", action == "red-hold", now)?;
                crate::node_drain::record_from(g, &mut hold, &from);
                let snapshot = guard.snapshot_mut();
                // A RED hold stands beside a plain hold; a drain takes it over, and the place of a drain or of the setter's own
                // maintenance. Every other plain hold waits under it, as do the node's bookings.
                let (taken, ended) = if action == "red-hold" {
                    (snapshot.red_holds.insert(node.to_owned(), hold.clone()), Vec::new())
                } else {
                    let red = snapshot.red_holds.remove(node);
                    let policy = crate::reserves::Policy::read(&snapshot.settings, &ctx.config.extra);
                    let own = |h: &NodeHold| {
                        let kind = crate::node_drain::strictness(h, policy.is_game_hold(h));
                        let foreign_owner = crate::node_drain::owner_tagged(h) && !crate::node_drain::asked_by_setter(g, h, &from);
                        !foreign_owner && (crate::node_drain::gen_of(h).is_some() && kind < 3 || crate::seat_lineage::same_seat(g, &h.holder, actor) && kind == 1)
                    };
                    let displaced = crate::node_drain::stand(snapshot, ctx.config, hold.clone(), own, now);
                    let taken = displaced.clone().filter(|h| crate::node_drain::gen_of(h).is_some()).or(red.clone());
                    (taken, displaced.into_iter().chain(red).collect())
                };
                let replaced = taken.and_then(|h| crate::node_drain::gen_of(&h).map(str::to_owned));
                guard.commit()?;
                // Every drain set that takes another hold's place, and every return that ends one, writes its journal line.
                crate::node_drain::journal(ctx.config, action, node, actor, &from, &ended, Some(hold.reason.as_str()), now);
                let snap = guard.snapshot();
                Ok(json!({
                    "ok": true, "node": node, "host": node, "action": action,
                    "gen": crate::node_drain::gen_of(&hold), "hold": crate::node_drain::hold_doc(&hold), "replaced_gen": replaced,
                    "running": crate::node_drain::running_on(snap, ctx.config, node),
                    "settings": crate::node_drain::settings_doc(snap, ctx.config),
                }))
            }
            "status" => {
                let snap = guard.snapshot();
                // "not held" of a mistyped name read as "in service".
                crate::node_drain::known(snap, node)?;
                let hold = crate::node_drain::returnable(snap, node, now);
                let holds: Vec<Value> = [snap.node_holds.get(node), snap.red_holds.get(node)].into_iter().flatten().chain(snap.under_holds.get(node).into_iter().flatten()).filter(|h| crate::node_drain::live(h, now)).map(crate::node_drain::hold_doc).collect();
                Ok(json!({
                    "ok": true, "node": node, "host": node, "held": hold.is_some(),
                    "gen": hold.and_then(crate::node_drain::gen_of), "hold": hold.map(crate::node_drain::hold_doc),
                    "holds": holds,
                    "running": crate::node_drain::running_on(snap, ctx.config, node),
                    "settings": crate::node_drain::settings_doc(snap, ctx.config),
                }))
            }
            "return" => {
                let gen = req_str(params, "gen")?;
                let canary = req_str(params, "canary_job")?;
                let from = crate::node_drain::caller_from(params);
                let target = {
                    let snap = guard.snapshot();
                    snap.red_holds.get(node)
                        .filter(|h| crate::node_drain::gen_of(h) == Some(gen))
                        .cloned()
                        .or_else(|| crate::node_drain::pick(snap, node, &|h| crate::node_drain::gen_of(h) == Some(gen)).cloned())
                };
                if let Some(h) = target.as_ref().filter(|h| {
                    crate::node_drain::owner_tagged(h)
                        && !crate::node_drain::asked_by_setter(ctx.config.fleet_global_dir(), h, &from)
                        && !crate::node_drain::person(&from)
                }) {
                    let reason = crate::node_lifecycle::display_maint_reason(&h.reason);
                    return Err(FabError::with_details(
                        crate::ErrorCode::Conflict,
                        format!("REFUSED: {node}'s hold '{reason}' is tagged owner: and ends early only by the seat that set it or a person; this return names neither: run `fab maint {node} clear --if-reason-prefix '{reason}'` as the owner (the console's Nodes press does)"),
                        json!({ "error_kind": "OWNER_HOLD", "host": node, "node": node, "gen": gen, "if_reason_prefix": reason }),
                    ));
                }
                if let Some(refused) = crate::node_drain::refuse_return(guard.snapshot(), node, gen, canary, now) {
                    return Err(refused);
                }
                let snapshot = guard.snapshot_mut();
                let ended = if snapshot.red_holds.get(node).and_then(crate::node_drain::gen_of) == Some(gen) { snapshot.red_holds.remove(node) } else { crate::node_drain::end(snapshot, node, |h| crate::node_drain::gen_of(h) == Some(gen), now) };
                guard.commit()?;
                crate::node_drain::journal(ctx.config, "return", node, actor, &from, &ended.into_iter().collect::<Vec<_>>(), None, now);
                Ok(json!({ "ok": true, "node": node, "host": node, "gen": gen, "released": true, "canary_job": canary, "probe": params.get("probe").cloned().unwrap_or(Value::Null) }))
            }
            other => Err(FabError::bad_request(format!("node.drain action '{other}': drain, red-hold, maintain, status or return"))),
        }
    }

    fn is_land_or_forge_job(job: &JobRecord) -> bool {
        let kind = job.extra.get("kind").and_then(Value::as_str).unwrap_or("");
        let exec = job.extra.get("executor").and_then(Value::as_str).unwrap_or("");
        kind.eq_ignore_ascii_case("LAND")
            || exec.eq_ignore_ascii_case("forge")
            || exec.eq_ignore_ascii_case("forge-land")
    }

    fn admission_closed_error(ctx: &RpcContext<'_>, op: &str) -> FabError {
        let reason = ctx
            .admission_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "admission closed for maintenance".to_owned());
        FabError::with_details(
            crate::ErrorCode::Draining,
            format!("admission is closed ({reason}); refusing op '{op}'"),
            json!({ "op": op, "admission_closed": true, "reason": reason, "resend_safe": true }),
        )
    }

    fn op_admin_admission(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        {
            let guard = ctx.lock_store()?;
            ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        }
        let action = params.get("action").and_then(Value::as_str);
        let closed_param = params.get("closed").and_then(Value::as_bool);
        match (action, closed_param) {
            (Some("close"), _) | (None, Some(true)) => {
                let reason = params
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("admin closed admission")
                    .to_owned();
                if let Ok(mut g) = ctx.admission_reason.lock() {
                    *g = Some(reason);
                }
                ctx.admission_closed.store(true, Ordering::SeqCst);
            }
            (Some("open"), _) | (None, Some(false)) => {
                ctx.admission_closed.store(false, Ordering::SeqCst);
                if let Ok(mut g) = ctx.admission_reason.lock() {
                    *g = None;
                }
            }
            (Some("status"), _) | (None, None) => {}
            (Some(other), _) => {
                return Err(FabError::bad_request(format!(
                    "admin.admission action must be 'close', 'open', or 'status' (got '{other}')"
                )));
            }
        }
        let closed = ctx.admission_closed.load(Ordering::SeqCst);
        let reason = ctx.admission_reason.lock().ok().and_then(|g| g.clone());
        Ok(json!({ "admission_closed": closed, "reason": reason }))
    }

    /// A dispatch barrier for a rollback or a drain before a restart (fabd_node.rs): `pause` fences dispatch (`JobEngine::pause_dispatch_lease`, a lease),
    /// `resume` lifts it, `status` reads it. The reply names the process that holds it, so the caller can tell the
    /// fabd serving now acknowledged it.
    fn op_admin_dispatch(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        {
            let guard = ctx.lock_store()?;
            ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        }
        // The lease's length is the server's (fabd.rollback_pause_ttl_s, default 120 s): one systemctl step's timeout
        // (60 s) and the stop's margin fit in it, and a rollback that dies holds fab's placement 2 min at most.
        let ttl_ms = {
            let guard = ctx.lock_store()?;
            crate::live_setting(&guard.snapshot().settings, ctx.config, "fabd.rollback_pause_ttl_s").and_then(Value::as_u64).filter(|s| *s > 0).unwrap_or(120)
        }.saturating_mul(1000);
        let id = || params.get("pause_id").and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or_else(|| FabError::bad_request("admin.dispatch pause, renew and resume name their pause_id"));
        let conflict = |why: String| FabError::new(crate::ErrorCode::Conflict, format!("admin.dispatch: {why}"));
        match params.get("action").and_then(Value::as_str).unwrap_or("status") {
            "pause" => {
                let not_after = params.get("not_after_ms").and_then(Value::as_u64)
                    .ok_or_else(|| FabError::bad_request("admin.dispatch pause carries not_after_ms, its deadline set when it was issued"))?;
                // Its `reason` (optional) rides in each queued job's reason beside the id.
                let reason = params.get("reason").and_then(Value::as_str);
                ctx.engine.pause_dispatch_lease(id()?, reason, not_after, ttl_ms).map_err(conflict)?;
            }
            "renew" => {
                let not_after = params.get("not_after_ms").and_then(Value::as_u64)
                    .ok_or_else(|| FabError::bad_request("admin.dispatch renew carries not_after_ms, its deadline set when it was issued"))?;
                ctx.engine.renew_dispatch_lease(id()?, not_after, ttl_ms).map_err(conflict)?;
            }
            // A resume carries the latest deadline its client issued under the id (not_after_ms): its cancel lasts that long.
            "resume" => ctx.engine.resume_dispatch_lease(id()?, ttl_ms, params.get("not_after_ms").and_then(Value::as_u64)).map_err(conflict)?,
            "status" => {}
            other => return Err(FabError::bad_request(format!("admin.dispatch action must be 'pause', 'renew', 'resume', or 'status' (got '{other}')"))),
        }
        let lease = ctx.engine.dispatch_lease();
        Ok(json!({ "dispatch_paused": lease.is_some(), "pause_id": lease.as_ref().map(|l| &l.0), "until_ms": lease.as_ref().map(|l| l.1),
            "now_ms": now_ms(), "ttl_s": ttl_ms / 1000, "pid": std::process::id(), "disk_policy": ctx.engine.effective_disk_policy() }))
    }

    fn op_admin_gateway(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        let action = params.get("action").and_then(Value::as_str).unwrap_or("status");
        let place_wait_s = ctx.engine.grant_policy(guard.snapshot()).hub_port_place_wait_s;
        if matches!(action, "key_lines" | "authorized_keys") {
            let named = params.get("bridge").and_then(Value::as_str).or_else(|| ctx.config.extra.get("gateway").and_then(Value::as_object).and_then(|g| g.get("bridge")).and_then(Value::as_str));
            let compiled = named.or_else(|| params.get("compiled").and_then(Value::as_str)).unwrap_or("bin/fabc-client");
            let argv = crate::door_bridge::gateway_bridge_argv(params.get("python").and_then(Value::as_str).unwrap_or("python3"), std::path::Path::new(compiled), std::path::Path::new(params.get("bridge_script").and_then(Value::as_str).unwrap_or("fabd/bridge.py")), named.is_some(), crate::door_bridge::BRIDGE_PROBE_TIMEOUT)?;
            let sock = params.get("bridge_socket").and_then(Value::as_str).unwrap_or(crate::daemon::DEFAULT_BRIDGE_REL);
            let mut key_lines = Vec::new();
            for p in guard.snapshot().principals.values().filter(|p| p.active) {
                for k in p.keys.iter().filter(|k| !k.revoked) { key_lines.push(crate::door_bridge::gateway_key_line(&argv, sock, &k.key_id, &k.public_key_hex)?); }
            }
            let compiled_bridge = argv.get(1).map(String::as_str) == Some(crate::door_bridge::DOOR_BRIDGE_FLAG);
            return Ok(json!({"gateway_action": action, "status": "ok", "bridge_argv": argv, "compiled_bridge": compiled_bridge, "key_lines": key_lines, "hub_port_place_wait_s": place_wait_s, "keep_on_loss": u64::from(crate::CLIENT_KEEP_ON_LOSS), "kept_wall_ms": crate::CLIENT_KEPT_WALL_MS, "lost_grace_s": ctx.config.client_lost_grace_s}));
        }
        if action == "status" && !ctx.config.extra.contains_key("gateway") {
            return Err(FabError::not_found("this fabd has no gateway"));
        }
        let mut resp = json!({"gateway_action": action, "status": "ok", "hub_port_place_wait_s": place_wait_s, "keep_on_loss": u64::from(crate::CLIENT_KEEP_ON_LOSS), "kept_wall_ms": crate::CLIENT_KEPT_WALL_MS, "lost_grace_s": ctx.config.client_lost_grace_s});
        if let Some(gw) = ctx.gateway {
            let g = gw.config();
            resp["gateway"] = json!({
                "bind": g.bind,
                "port": g.port,
                "bridge_socket": g.bridge_socket.display().to_string(),
                "host_public_key": gw.host_public_key(),
                "sshd_pid": gw.sshd_pid(),
            });
        }
        Ok(resp)
    }

    fn op_admin_node_key(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let host = req_str(params, "host")?;
        let guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        Err(FabError::not_found(format!("this fabd holds no node key for '{host}' and configures none")))
    }

    fn op_admin_stats(ctx: &RpcContext<'_>, actor: &str) -> Result<Value, FabError> {
        let guard = ctx.lock_store()?;
        ctx.policy
            .authorize(guard.as_ref(), actor, "admin.stats", None, None)?;
        let snap = guard.snapshot();
        let mut jobs_by_state: BTreeMap<String, usize> = BTreeMap::new();
        let (mut live_jobs, mut live_land_jobs) = (0usize, 0usize);
        for j in snap.jobs.values() {
            let st = serde_json::to_value(j.state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "UNKNOWN".to_owned());
            *jobs_by_state.entry(st).or_insert(0) += 1;
            if j.state.is_live() {
                live_jobs += 1;
                if Self::is_land_or_forge_job(j) {
                    live_land_jobs += 1;
                }
            }
        }
        let admission_closed = ctx.admission_closed.load(Ordering::SeqCst);
        let (principal_connections, job_wait_charges) = ctx.conn_accounting.lock().map(|a| {
            (a.principal_conns.clone(), a.job_waits.iter().map(|((p, j), &c)| (format!("{p}:{j}"), c)).collect::<BTreeMap<_, _>>())
        }).unwrap_or_default();
        Ok(json!({
            "schema_version": snap.schema_version,
            "writer_epoch": snap.writer_epoch,
            "audit_seq": snap.audit_seq,
            "audit_head_hash": snap.audit_head_hash,
            "principals": snap.principals.len(),
            "projects": snap.projects.len(),
            "repos": snap.repos.len(),
            "jobs": snap.jobs.len(),
            "jobs_by_state": jobs_by_state,
            "live_jobs": live_jobs,
            "live_land_jobs": live_land_jobs,
            "admission_closed": admission_closed,
            "nodes": snap.nodes.len(),
            "receipts": snap.receipts.len(),
            "land_reserve_cores": ctx.config.land_reserve_cores,
            "land_reserve": FabConfig::live_reserve_words::<u32>(&snap.settings, "fab.land_reserve").unwrap_or_else(|| ctx.config.land_reserve.clone()),
            "land_disk_reserve_gb": FabConfig::live_reserve_words::<u64>(&snap.settings, "fab.land_disk_reserve_gb").unwrap_or_else(|| ctx.config.land_disk_reserve_gb.clone()),
            "reserve_priorities": ctx.config.reserve_priorities,
            "node_min_free_gb": ctx.config.node_min_free_gb,
            "disk_claims": ctx.config.disk_claims,
            "learned_scratch": ctx.config.learned_scratch,
            "target_slots_reserve": ctx.config.target_slots_reserve,
            "disk_full_requeue": ctx.config.disk_full_requeue,
            "jobmeter": ctx.engine.jobmeter_stats(),
            "store_lock": ctx.engine.store_lock_stats(),
            "principal_connections": principal_connections,
            "job_wait_charges": job_wait_charges,
        }))
    }

    // -----------------------------------------------------------------------
    // Forge Credentials
    // -----------------------------------------------------------------------

    fn op_forge_key_create(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let project = req_str(params, "project")?;
        let repo = req_str(params, "repo")?;
        let forge = params
            .get("forge")
            .and_then(Value::as_str)
            .unwrap_or("github");
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        let repo_key = format!("{project}/{repo}");
        if !guard.snapshot().repos.contains_key(&repo_key) {
            return Err(FabError::not_found(format!("repo '{repo_key}' not found")));
        }
        let key_id = format!("fk_{}", hex_encode(&random_bytes::<6>()?));
        let fingerprint = sha256_hex(&random_bytes::<32>()?);
        let rec = ForgeKeyRecord {
            key_id: key_id.clone(),
            project: project.to_owned(),
            forge: forge.to_owned(),
            fingerprint,
            revoked: false,
            created_ms: now_ms(),
            extra: BTreeMap::new(),
        };
        guard.snapshot_mut().forge_keys.insert(key_id, rec.clone());
        guard.commit()?;
        Ok(json!({ "forge_key": rec }))
    }

    fn op_forge_key_revoke(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let key_id = req_str(params, "key_id")?;
        let mut guard = ctx.lock_store()?;
        ctx.policy.ensure_domain_admin(guard.as_ref(), actor)?;
        let rec = guard
            .snapshot_mut()
            .forge_keys
            .get_mut(key_id)
            .ok_or_else(|| FabError::not_found(format!("forge key '{key_id}' not found")))?;
        rec.revoked = true;
        guard.commit()?;
        Ok(json!({ "key_id": key_id, "revoked": true }))
    }

    // -----------------------------------------------------------------------
    // Notary Witness
    // -----------------------------------------------------------------------

    fn op_witness_put(
        ctx: &RpcContext<'_>,
        actor: &str,
        params: &Value,
    ) -> Result<Value, FabError> {
        let stream = req_str(params, "stream")?;
        let seq = params
            .get("seq")
            .and_then(Value::as_u64)
            .ok_or_else(|| FabError::bad_request("missing 'seq'"))?;
        let prev_hash = req_str(params, "prev_hash")?;
        let commit_hash = req_str(params, "commit_hash")?;
        let project = params.get("project").and_then(Value::as_str);
        let repo = params.get("repo").and_then(Value::as_str);
        let mut guard = ctx.lock_store()?;
        Self::authorize_any_cap(
            guard.as_ref(),
            ctx.policy,
            actor,
            &["witness.write", "witness.put"],
            project,
            repo,
        )?;
        witness::witness_put(guard.as_mut(), stream, seq, prev_hash, commit_hash, actor)
    }

    fn op_witness_heads(ctx: &RpcContext<'_>, actor: &str, params: &Value) -> Result<Value, FabError> {
        let stream = params.get("stream").and_then(Value::as_str);
        let project = params.get("project").and_then(Value::as_str);
        let repo = params.get("repo").and_then(Value::as_str);
        let guard = ctx.lock_store()?;
        ctx.policy
            .authorize(guard.as_ref(), actor, "witness.read", project, repo)?;
        Ok(witness::witness_heads(guard.as_ref(), stream))
    }

    // -----------------------------------------------------------------------
    // Worktree
    // -----------------------------------------------------------------------
}

/// A booking's book as `node.holds` answers it, for a person to read: its holder by name, as `fab book list --ended`
/// names one. The row's own `holder` beside it stays the id.
fn named_book(global: Option<&std::path::Path>, b: &crate::store::NodeBooking, principals: &BTreeMap<String, crate::store::Principal>) -> Value {
    let mut book = crate::engine::JobEngine::booking_doc(b);
    let resolved = crate::seat_lineage::current_name(global, &crate::sqlite_store::holder_name(&b.owner, principals));
    book["holder"] = json!(resolved);
    book
}

fn req_str<'a>(params: &'a Value, field: &str) -> Result<&'a str, FabError> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FabError::bad_request(format!("missing or empty '{field}'")))
}

/// The project a job-id request names (already canonical: `canonical_scope` ran), or None when it names none.
fn request_project(params: &Value) -> Option<&str> {
    params.get("project").and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn req_str_any<'a>(params: &'a Value, fields: &[&str]) -> Result<&'a str, FabError> {
    for field in fields {
        if let Some(val) = params
            .get(*field)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Ok(val);
        }
    }
    Err(FabError::bad_request(format!(
        "missing or empty '{}'",
        fields.join("' or '")
    )))
}

const EFFECTIVE_POLICY_PREFIXES: [&str; 4] = ["placement.", "admit.", "job.", "dispatch."];
/// What a project of [RpcDispatcher::op_member_onboard] carries: which seat's first test made it, for which login, when.
pub(crate) const ONBOARDED_KEY: &str = "onboarded";
/// What [RpcDispatcher::op_member_take_back] took, so the next first test gives back only that and nothing more: the kinds it
/// revoked, and the time it revoked them at. A right an admin revoked by hand is not here, so it does not come back.
pub(crate) const FORGOT_KEY: &str = "forgot";
/// The names a project had before (admin.project.rename); it answers to each.
pub(crate) const FORMER_KEY: &str = "former_names";
/// An admin's own way to add a project, for the refusals of a first test.
const ADD_BY_HAND: &str = "fabd admin project.add, repo.add and grant.add";
const ONBOARD_HELD_CAPS: [&str; 4] = ["job.submit", "source.put", "job.read", "job.cancel"];
const SERVES_TEXT: [(&str, usize); 6] = [("seat", 120), ("session", 200), ("lane", 512), ("pass", 200), ("sha", 64), ("blocks", 40)];

fn valid_serves_blocks(s: &str) -> bool {
    let Some((n, t)) = s.split_once('@') else { return false };
    if !(1..=6).contains(&n.len()) || !n.bytes().all(|b| b.is_ascii_digit()) || n.starts_with('0') { return false; }
    let (whole, frac) = match t.split_once('.') { Some((w, f)) => (w, Some(f)), None => (t, None) };
    (1..=11).contains(&whole.len()) && whole.bytes().all(|b| b.is_ascii_digit())
        && frac.is_none_or(|f| (1..=6).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()))
}

/// A placement list of node names. One of another shape is refused: read as empty, it was accepted and dropped.
fn host_list(placement: &serde_json::Map<String, Value>, field: &str) -> Result<Vec<String>, FabError> {
    let refuse = || FabError::bad_request(format!("placement.{field} must be a list of node names"));
    match placement.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(names)) => names.iter().map(|n| n.as_str().filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(refuse)).collect(),
        Some(_) => Err(refuse()),
    }
}

fn serves_spec(value: &Value) -> Result<Value, FabError> {
    let invalid = FabError::bad_request;
    let map = value.as_object().filter(|m| !m.is_empty())
        .ok_or_else(|| invalid("serves must be an object of {seat, session, lane, pass, sha, blocks, land}".to_owned()))?;
    let mut unknown: Vec<&str> = map.keys().map(String::as_str).filter(|k| *k != "land" && !SERVES_TEXT.iter().any(|(name, _)| name == k)).collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(invalid(format!("serves names no field {}", unknown.join(","))));
    }
    let mut out = serde_json::Map::new();
    for (name, limit) in SERVES_TEXT {
        let Some(text) = map.get(name) else { continue };
        let ok = text.as_str().filter(|t| { let n = t.chars().count(); n > 0 && n <= limit && t.chars().all(|c| !c.is_control()) });
        let text = ok.ok_or_else(|| invalid(format!("serves.{name} must be one printable line of 1 to {limit} characters")))?;
        if name == "blocks" && !valid_serves_blocks(text) {
            return Err(invalid("serves.blocks must be N@T: N whole records waiting since T, epoch seconds".to_owned()));
        }
        out.insert(name.to_owned(), json!(text));
    }
    if let Some(land) = map.get("land") {
        let pair = land.as_object().filter(|l| l.len() == 2 && l.contains_key("base") && l.contains_key("head"))
            .ok_or_else(|| invalid("serves.land must be {base, head}: the tested pair the rung proves".to_owned()))?;
        let mut kept = serde_json::Map::new();
        for name in ["base", "head"] {
            let id = pair[name].as_str().filter(|t| (t.len() == 40 || t.len() == 64) && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                .ok_or_else(|| invalid(format!("serves.land.{name} must be one commit id")))?;
            kept.insert(name.to_owned(), json!(id));
        }
        out.insert("land".to_owned(), Value::Object(kept));
    }
    Ok(Value::Object(out))
}

/// The hello feature of a fabd that realizes or refuses the following asks by name
/// rather than keeping it unread in the request's extra map: go/client/internal/fabd sends `state`
/// or a `fab-step-plan` argv only to a fabd naming it, so no older fabd drops one silently.
pub const SUBMIT_FIELDS_CLOSED_FEATURE: &str = "submit-fields-closed/1";

/// Refuses unsupported state before anything is kept.
fn refuse_unserved_state(params: &Value) -> Result<(), FabError> {
    if let Some(state) = params.get("state").filter(|v| !v.is_null()) {
        let name = state.as_str().ok_or_else(|| FabError::new(crate::ErrorCode::Invalid, "state names a state home"))?;
        let project = params.get("project").and_then(Value::as_str).unwrap_or_default();
        return Err(FabError::new(
            crate::ErrorCode::StateUnconfigured,
            format!("no state home '{name}' for project {project}: the setting policy.state.homes names only none"),
        ));
    }
    Ok(())
}

/// `secrets`, the names `fab run --secret NAME` sends. No authority that could release a value was ever bound, so such a
/// job was refused at launch until the `secrets` field fell unread into `extra` and the job ran without what it asked for.
/// The answer never repeats the field: a caller may have written the value itself there.
fn refuse_unserved_secrets(params: &Value) -> Result<(), FabError> {
    match params.get("secrets") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(names)) if names.is_empty() => Ok(()),
        Some(_) => Err(FabError::new(
            crate::ErrorCode::SecretAuthorityUnbound,
            "secrets: this fabd delivers no secret to a job, so the job would run without the ones it names; nothing was submitted",
        )),
    }
}


fn job_list_submitted_by(
    snap: &crate::store::StoreSnapshot,
    default_fleet: &str,
    raw: &str,
) -> String {
    if raw.contains('/') {
        return raw.to_owned();
    }
    if let Some(p) = snap.principals.get(raw) {
        let fleet = p
            .extra
            .get("fleet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_fleet);
        let name = p
            .extra
            .get("fleet_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&p.name);
        if !fleet.is_empty() {
            return format!("{fleet}/{name}");
        }
    } else if !default_fleet.is_empty() && !raw.is_empty() {
        return format!("{default_fleet}/{raw}");
    }
    raw.to_owned()
}

fn job_fleet_of(
    snap: &crate::store::StoreSnapshot,
    default_fleet: &str,
    raw: &str,
) -> Option<String> {
    if let Some((fleet, _)) = raw.split_once('/') {
        return (!fleet.is_empty()).then(|| fleet.to_owned());
    }
    if let Some(p) = snap.principals.get(raw) {
        let fleet = p
            .extra
            .get("fleet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_fleet);
        return (!fleet.is_empty()).then(|| fleet.to_owned());
    }
    (!default_fleet.is_empty()).then(|| default_fleet.to_owned())
}

fn job_matches_submitted_by(
    snap: &crate::store::StoreSnapshot,
    default_fleet: &str,
    job: &JobRecord,
    formatted: &str,
    want: &str,
) -> bool {
    if job.submitted_by == want || formatted == want {
        return true;
    }
    if let Some(p) = snap.principals.get(&job.submitted_by) {
        let fleet = p
            .extra
            .get("fleet")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_fleet);
        if !fleet.is_empty() && format!("{fleet}/{}", p.name) == want {
            return true;
        }
    }
    false
}

pub(crate) const WRITTEN_BYTES_KEY: &str = "written_bytes";

/// What one attempt is known to have written: its end reading's busiest drive, or the watchdog sweep's last look
/// (`write_io.bytes`) where that says more. The busiest and not the sum, since a drive stacked on another counts the
/// same bytes again: a lower bound. A sweep alone missed what came after it (job_c39b623164e970f760aa2a3b: 3.3 GB, said 0).
/// None when no reading was taken: null, never a zero nobody measured.
fn attempt_written_bytes(att: &crate::store::AttemptRecord) -> Value {
    let swept = att.extra.get(crate::write_rate::ATTEMPT_IO_KEY).and_then(|v| v.get("bytes")).and_then(Value::as_u64);
    let drives = att.extra.get("terminal_resources").and_then(|r| r.get("drives")).and_then(Value::as_array);
    let ended = drives.into_iter().flatten().filter_map(|d| d.get("written_bytes")?.as_u64()).max();
    json!(swept.max(ended))
}

/// What the checkout Fab wrote for this attempt stood in its own record (`checkoutwrote-v1`): write_bytes less
/// cancelled_write_bytes of the shell that made it, charged by the kernel for each ended child. Null where the node read
/// none or its /proc did not read: unknown, never 0.
fn attempt_fab_wrote_bytes(att: &crate::store::AttemptRecord) -> Value {
    let wrote = att.extra.get("terminal_resources").and_then(|r| r.get("checkout_wrote_bytes")).and_then(Value::as_u64);
    json!(wrote)
}

/// What _lay_fold wrote when the node laid this filler's layer into the project's next shared folder, in its record
/// (`foldwrote-v1`, the node's `$ATT.foldwrote`). Null where no folder was made: unknown, never 0. Shown by `fab job
/// get` beside `fab_wrote_bytes`.
fn attempt_fold_wrote_bytes(att: &crate::store::AttemptRecord) -> Value {
    let wrote = att.extra.get("terminal_resources").and_then(|r| r.get("fold_wrote_bytes")).and_then(Value::as_u64);
    json!(wrote)
}

/// What the attempts of one job are known to have written between them: the sum of what each says, None where none does.
fn job_written_bytes(snap: &crate::store::StoreSnapshot, job: &JobRecord) -> Value {
    let mut total: Option<u64> = None;
    for att in snap
        .attempts
        .values()
        .filter(|a| a.job_id == job.job_id)
    {
        if let Some(b) = attempt_written_bytes(att).as_u64() {
            total = Some(total.unwrap_or(0).saturating_add(b));
        }
    }
    match total { Some(t) => json!(t), None => Value::Null }
}

fn attempt_doc(
    att: &crate::store::AttemptRecord,
    job: &JobRecord,
    snap: &crate::store::StoreSnapshot,
) -> Value {
    let node_rec = snap.nodes.get(&att.host);
    let existing_cont = att.extra.get("contention").and_then(Value::as_object);
    let cont_node = existing_cont
        .and_then(|c| c.get("node"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&att.host);
    let cont_boot = existing_cont
        .and_then(|c| c.get("node_boot_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            att.extra
                .get("node_boot_id")
                .or_else(|| att.extra.get("boot_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
        .or_else(|| node_rec.and_then(crate::probe::boot_id_of));
    let cont_exec = existing_cont
        .and_then(|c| c.get("executor"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            att.extra
                .get("executor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            job.extra
                .get("executor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| node_rec.map(RpcDispatcher::node_executor))
        .unwrap_or(if att.host == "local" { "local" } else { "nodes" });
    let mut contention = existing_cont.cloned().unwrap_or_default();
    contention.insert("node".to_owned(), json!(cont_node));
    contention.insert(
        "node_boot_id".to_owned(),
        cont_boot.map(Value::String).unwrap_or(Value::Null),
    );
    contention.insert("executor".to_owned(), json!(cont_exec));

    let mut obj = serde_json::Map::new();
    obj.insert("attempt_id".to_owned(), json!(att.attempt_id));
    obj.insert("job_id".to_owned(), json!(att.job_id));
    obj.insert(
        "fence".to_owned(),
        att.extra
            .get("fence")
            .cloned()
            .unwrap_or_else(|| json!(att.attempt_num)),
    );
    obj.insert("node".to_owned(), json!(att.host));
    obj.insert("state".to_owned(), json!(att.state));
    obj.insert("exit_code".to_owned(), json!(att.exit_code));
    if let Some(ref reason) = att.reason {
        obj.insert("reason".to_owned(), json!(reason));
    }
    if att.state == JobState::Failed {
        let fc = att
            .extra
            .get(FAILURE_CLASS_KEY)
            .and_then(Value::as_str)
            .and_then(FailureClass::parse)
            .unwrap_or_else(|| classify_failure(att.exit_code, att.reason.as_deref()));
        obj.insert(FAILURE_CLASS_KEY.to_owned(), json!(fc.as_str()));
    }
    obj.insert("started_ms".to_owned(), json!(att.started_ms));
    obj.insert("finished_ms".to_owned(), json!(att.finished_ms));
    obj.insert("log_path".to_owned(), json!(att.log_path));
    obj.insert(WRITTEN_BYTES_KEY.to_owned(), attempt_written_bytes(att));
    obj.insert("fab_wrote_bytes".to_owned(), attempt_fab_wrote_bytes(att));
    obj.insert("fold_wrote_bytes".to_owned(), attempt_fold_wrote_bytes(att));
    if let Some(iso) = att.extra.get("isolation").filter(|v| !v.is_null()) {
        obj.insert("isolation".to_owned(), iso.clone());
    }
    if let Some(wait) = att.extra.get(crate::engine::LAUNCH_WAIT_KEY) { obj.insert(crate::engine::LAUNCH_WAIT_KEY.to_owned(), wait.clone()); }
    obj.insert("contention".to_owned(), Value::Object(contention));
    Value::Object(obj)
}

pub(crate) fn job_doc_with_snapshot(
    engine: &JobEngine,
    job: &JobRecord,
    snap: &crate::store::StoreSnapshot,
) -> Value {
    let mut val = job_doc(job);
    // How long an ended job stood waiting, in words, when it was much of its run (node_runner::Waited).
    let said = job.current_attempt_id.as_ref().and_then(|id| snap.attempts.get(id)).zip(job.finished_ms).and_then(|(att, end)| {
        let ended: crate::node_runner::TerminalResources = serde_json::from_value(job.extra.get("terminal_resources")?.clone()).ok()?;
        ended.waited?.line(end.saturating_sub(att.started_ms))
    });
    if let (Some(line), Some(doc)) = (said, val.as_object_mut()) { doc.insert("waited".to_owned(), json!(line)); }
    // What a live job uses now, over its busy window; absent before two readings, never a zero nobody measured.
    if let (true, Some(cores), Some(doc)) = (job.state.is_live(), engine.busy_of(&job.job_id), val.as_object_mut()) {
        doc.insert("busy".to_owned(), json!({ "cores": (cores * 100.0).round() / 100.0 }));
    }
    let mut matching: Vec<&crate::store::AttemptRecord> = snap
        .attempts
        .values()
        .filter(|att| {
            att.job_id == job.job_id
                && att
                    .extra
                    .get("project")
                    .or_else(|| att.extra.get("project_id"))
                    .and_then(Value::as_str)
                    .is_none_or(|p| p == job.project)
        })
        .collect();
    matching.sort_by(|a, b| {
        let a_ms = a
            .extra
            .get("created_ms")
            .and_then(Value::as_u64)
            .unwrap_or(a.started_ms);
        let b_ms = b
            .extra
            .get("created_ms")
            .and_then(Value::as_u64)
            .unwrap_or(b.started_ms);
        a_ms.cmp(&b_ms)
            .then_with(|| a.attempt_num.cmp(&b.attempt_num))
            .then_with(|| a.attempt_id.cmp(&b.attempt_id))
    });
    let attempts: Vec<Value> = matching
        .iter()
        .map(|att| attempt_doc(att, job, snap))
        .collect();
    if let Some(obj) = val.as_object_mut() {
        if let Some(iso) = matching
            .last()
            .and_then(|att| att.extra.get("isolation"))
            .filter(|v| !v.is_null() && obj.get("isolation").is_none_or(Value::is_null))
        {
            obj.insert("isolation".to_owned(), iso.clone());
        }
        if obj
            .get("executor")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            let resolved_exec = attempts
                .last()
                .and_then(|a| a.get("contention"))
                .and_then(|c| c.get("executor"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    job.assigned_host
                        .as_deref()
                        .and_then(|h| snap.nodes.get(h))
                        .map(RpcDispatcher::node_executor)
                })
                .or_else(|| {
                    job.assigned_host
                        .as_deref()
                        .map(|h| if h == "local" { "local" } else { "nodes" })
                })
                .or_else(|| {
                    job.extra
                        .get("placement")
                        .and_then(|p| p.get("executor"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    snap.settings
                        .get("default_executor")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                });
            if let Some(ex) = resolved_exec {
                obj.insert("executor".to_owned(), json!(ex));
            }
        }
        if let Some(last_c) = attempts
            .last()
            .and_then(|a| a.get("contention"))
            .filter(|_| obj.get("contention").is_none_or(Value::is_null))
        {
            obj.insert("contention".to_owned(), last_c.clone());
        }
        obj.insert("attempts".to_owned(), Value::Array(attempts));
        obj.insert(WRITTEN_BYTES_KEY.to_owned(), job_written_bytes(snap, job));
        if job.pin_host.as_deref().is_some_and(|h| !h.is_empty()) {
            let why = job.extra.get("strict_reason").and_then(Value::as_str);
            let (binds, why) = if engine.pin_hard(job.strict, &job.extra) {
                ("hard", json!(why.unwrap_or("strict")))
            } else if job.strict {
                ("preference", json!(format!("{} binds as a preference; {}",
                    why.unwrap_or(crate::engine::VERB_PIN_WHY), crate::engine::hold_it_there(job.pin_host.as_deref().unwrap_or("NODE")))))
            } else {
                ("preference", Value::Null)
            };
            obj.insert("pin_binds".to_owned(), json!(binds));
            obj.insert("pin_binds_why".to_owned(), why);
        }
        if job.state == JobState::Accepted {
            let waiting_on = RpcDispatcher::job_waiting_on(engine, job, now_ms(), snap);
            if let Some(queue) = obj.get_mut("queue").and_then(Value::as_object_mut) {
                queue.insert("waiting_on".to_owned(), json!(waiting_on));
            }
        } else if let Some(queue) = obj.get_mut("queue").and_then(Value::as_object_mut) {
            let began = matching.last().map(|att| att.started_ms).filter(|ms| *ms >= job.entered_ms());
            queue.insert("waited_s".to_owned(), json!(began.map(|ms| job.waited_ms(ms) / 1000)));
        }
        // RUNNING with no command yet: a launch that waits its turn (a source ship) says so as the reason.
        if job.state == JobState::Running {
            if let Some(wait) = job.current_attempt_id.as_deref().and_then(|a| engine.launch_wait(a)) {
                if wait.waiting { obj.insert("reason".to_owned(), json!(wait.why)); }
                obj.insert(crate::engine::LAUNCH_WAIT_KEY.to_owned(), json!(wait));
            }
        }
    }
    val
}

// place_among gives an explicit floor precedence even when it equals the land default.
fn floor_source(job: &JobRecord) -> &'static str {
    if JobEngine::own_floor_milli(&job.extra).is_none() {
        crate::reserves::LAND_FLOOR_KEY
    } else if job.extra.get("min_core_speed_source").and_then(Value::as_str) == Some("project") {
        "project gate.min_core_speed"
    } else {
        "job --min-core-speed"
    }
}

// Use the actual refusal, not today's setting: a soft floor may already have given way.
fn refused_speed(reason: &str) -> Option<f64> {
    reason.split(';').find_map(|clause| {
        let (before, rest) = clause.split_once("the floor ")?;
        let number = rest.split([',', ' ']).next()?;
        let under = before.ends_with("is under ") && before.contains(" core speed ");
        let timed = rest[number.len()..].starts_with(" holds ") && (before.contains("would finish it") || before.contains("is stalled"));
        if !under && !timed { return None; }
        number.parse::<f64>().ok().filter(|n| n.is_finite() && *n > 0.0)
    })
}

fn site_wait_reason(job: &JobRecord) -> String {
    let reason = job.extra.get("last_reason").and_then(Value::as_str).unwrap_or_default();
    let first = reason.split(';').next().unwrap_or_default().trim();
    let first = first.strip_prefix("CORE_BLOCKED: ").unwrap_or(first);
    let first = first.strip_prefix("placement: ").unwrap_or(first);
    // rule_key can also return a word supplied by the caller. Only publish known categories.
    let rule = crate::pass_overs::rule_key(first, false, false, false, false);
    let why = match rule.as_str() {
        "claims_capacity" | "insufficient_cores" | "core_blocked" | "fab_want" => "not enough free cores",
        "node_held" => return "node held".to_owned(), "booked_cores" | "node_booked" => "cores booked",
        "finish_hold" => "waiting for an earlier expected finish", "kept_to_sleep" => "an overflow node kept free to sleep", "node_requirement_unmet" => "node requirement unmet",
        "disk_blocked" | "disk" => "disk space", "memory_admission" | "memory_blocked" => "memory",
        "stall" | "node_loaded" => "node load", "io_settle" => "I/O settling",
        "reserve_threads" | "owed_least" => "reserved cores", "shadow_withdrawal" => "shadow withdrawal",
        "speed_floor" => "speed floor", _ if reason.is_empty() => "placement not yet reported",
        _ => crate::engine::classify_block_kind(first).unwrap_or("placement refused"),
    };
    if let Some(n) = refused_speed(reason) {
        let floor = format!("speed floor {n} ({})", floor_source(job));
        if refused_speed(first).is_some() { floor } else { format!("{why}; {floor}") }
    } else { why.to_owned() }
}

fn queued_reason(job: &JobRecord) -> Option<Value> {
    let reason = job.extra.get("last_reason").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|reason| {
        if refused_speed(reason).is_some() { format!("{reason}; speed floor set by {}", floor_source(job)) } else { reason.to_owned() }
    });
    let raised = job.extra.get(crate::engine::PRIORITY_RAISED_KEY).filter(|_| job.priority == "p0").and_then(Value::as_str).map(str::to_owned);
    [reason, raised].into_iter().flatten().reduce(|a, b| format!("{a}; {b}")).map(Value::String)
}

pub(crate) fn job_doc(job: &JobRecord) -> Value {
    let mut val = serde_json::to_value(job).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert("id".to_owned(), json!(job.job_id));
        obj.insert("node".to_owned(), job.assigned_host.as_ref().map(|h| Value::String(h.clone())).unwrap_or(Value::Null));
        obj.insert("terminal".to_owned(), Value::Bool(job.state.is_terminal()));
        // Dispatch can take a refunded run before the woken waiter reads its queued revision.
        // Carry that revision's reason out of attempt history, not over the next run's own news.
        if matches!(job.state, JobState::Dispatched | JobState::Running) && job.requeue_count > 0 {
            let last = job.extra.get(crate::engine::ATTEMPT_HISTORY_KEY).and_then(Value::as_array).and_then(|a| a.last());
            if last.is_some_and(|a| a["reason"] == crate::engine::RESTART_REQUEUED_REASON) {
                obj.entry("reason").or_insert_with(|| json!(crate::engine::RESTART_REQUEUED_REASON));
            }
        }
        // Follow prints the state line once per change. Keep its timestamp stable across polls.
        if job.state == JobState::Running {
            if let Some(note) = job.extra.get("node_unread").filter(|n| n["attempt"].as_str() == job.current_attempt_id.as_deref()) {
                obj.insert("reason".into(), note["reason"].clone());
            }
        }
        match job.effective_failure_class() {
            Some(fc) => { obj.insert(FAILURE_CLASS_KEY.to_owned(), json!(fc.as_str())); }
            None => { obj.remove(FAILURE_CLASS_KEY); }
        }
        let queued = job.entered_ms();
        if job.requeue_count > 0 { obj.insert("requeued_at".to_owned(), json!(queued)); }
        obj.insert("placement_disk".to_owned(), if job.state == JobState::Accepted { job.extra.get("placement_disk").cloned().unwrap_or(Value::Null) } else { Value::Null });
        let waited = (job.state == JobState::Accepted).then(|| job.waited_ms(now_ms()) / 1000);
        obj.insert("queue".to_owned(), json!({ "waited_s": waited, "queued_ms": queued, "requeue_count": job.requeue_count }));
        if job.state == JobState::Accepted {
            if let Some(reason) = queued_reason(job) {
                obj.insert("reason".to_owned(), reason);
            }
        }

        if obj.get("project_id").is_none_or(Value::is_null) {
            obj.insert("project_id".to_owned(), json!(job.project));
        }
        if obj.get("repo_id").is_none_or(Value::is_null) {
            obj.insert("repo_id".to_owned(), json!(job.repo));
        }
        if obj.get("argv").is_none_or(Value::is_null) {
            obj.insert("argv".to_owned(), json!(job.command));
        }
        if obj.get("created_at").is_none_or(Value::is_null) {
            obj.insert("created_at".to_owned(), json!(job.created_ms as f64 / 1000.0));
        }
        if let Some(ms) = job
            .finished_ms
            .filter(|_| obj.get("finished_at").is_none_or(Value::is_null))
        {
            obj.insert("finished_at".to_owned(), json!(ms as f64 / 1000.0));
        }
        if obj.get("grant").is_none_or(Value::is_null) {
            obj.insert("grant".to_owned(), json!(job.allocated_cores));
        }
        let cpu_cores = if job.allocated_cores > 0 {
            job.allocated_cores
        } else {
            job.max_cores.max(1)
        };
        let cpu_millicores = u64::from(cpu_cores).saturating_mul(1000);
        let cpu_min_millicores = job
            .extra
            .get("cpu_min_millicores")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| u64::from(job.min_cores.max(1)).saturating_mul(1000));
        let wall_ms = job
            .extra
            .get("wall_ms")
            .and_then(Value::as_u64)
            .filter(|w| *w > 0)
            .or_else(|| (job.timeout_secs > 0).then(|| job.timeout_secs.saturating_mul(1000)));
        if obj.get("resources").is_none_or(Value::is_null) {
            obj.insert("resources".to_owned(), json!({}));
        }
        if let Some(res) = obj.get_mut("resources").and_then(Value::as_object_mut) {
            let asked_milli = job.extra.get("cpu_millicores_asked").and_then(Value::as_u64)
                .or_else(|| res.get("cpu_millicores").and_then(Value::as_u64).filter(|&m| m > 0))
                .unwrap_or_else(|| u64::from(job.max_cores.max(1)).saturating_mul(1000));
            res.entry("cpu_millicores_asked".to_owned()).or_insert_with(|| json!(asked_milli));
            res.entry("cpu_millicores".to_owned()).or_insert_with(|| json!(cpu_millicores));
            res.entry("cpu_min_millicores".to_owned()).or_insert_with(|| json!(cpu_min_millicores));
            if let Some(w) = wall_ms {
                res.entry("wall_ms".to_owned()).or_insert_with(|| json!(w));
            }
            if let Some(memory) = job.extra.get("memory_ask_bytes").and_then(Value::as_u64) {
                res.entry("memory_bytes".to_owned()).or_insert_with(|| json!(memory));
            }
            let scratch = job.extra.get("scratch_ask_bytes").and_then(Value::as_u64)
                .filter(|&bytes| bytes > 0).unwrap_or(job.scratch_bytes);
            res.entry("scratch_bytes".to_owned()).or_insert_with(|| json!(scratch));
        }
        if obj.get("kind").is_none_or(Value::is_null) && job.land_priority && job.extra.contains_key("land") {
            obj.insert("kind".to_owned(), json!("LAND"));
        }
        if let Some(tree) = job
            .extra
            .get("verified_tree")
            .filter(|v| !v.is_null() && obj.get("tree").is_none_or(Value::is_null))
        {
            obj.insert("tree".to_owned(), tree.clone());
        }
    }
    val
}

/// The filters of `job.list` that only the job's own record answers, one judge for the list in memory and the finished
/// one.
struct SpecFilters<'a> {
    kind: Option<&'a str>,
    failure_class: Option<FailureClass>,
    tree: Option<&'a str>,
    lane: Option<&'a str>,
    seat: Option<&'a str>,
}

impl SpecFilters<'_> {
    fn matches(&self, ctx: &RpcContext<'_>, job: &JobRecord) -> bool {
        self.kind.is_none_or(|k| RpcDispatcher::job_kind_str(job) == k)
            && self.failure_class.is_none_or(|fc| job.effective_failure_class() == Some(fc))
            && self.tree.is_none_or(|want| job_tree(job).is_some_and(|t| t.eq_ignore_ascii_case(want)))
            && self.lane.is_none_or(|want| job_lane(job) == Some(want))
            && self.seat.is_none_or(|want| {
                job.extra.get("serves").and_then(|s| s.get("seat")).and_then(Value::as_str)
                    .is_some_and(|s| crate::seat_lineage::same_seat(ctx.config.fleet_global_dir(), s, want))
            })
    }
}

fn job_tree(job: &JobRecord) -> Option<&str> {
    job.extra
        .get("tree")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            job.extra
                .get("verified_tree")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

fn strip_lane_suffix(lane: &str) -> &str {
    lane.split('~').next().unwrap_or(lane)
}

fn job_lane(job: &JobRecord) -> Option<&str> {
    job.extra
        .get(crate::engine::overtaken::LANE_HEAD_KEY)
        .and_then(|v| v.get("lane"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            job.extra
                .get("serves")
                .and_then(|v| v.get("lane"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(strip_lane_suffix)
        .filter(|s| !s.is_empty())
}

const COMPACT_COMMAND_MAX_CHARS: usize = 300;
/// Higher bounded char cap for compact test commands so multi-test `--exact` `cargo test` and
/// `go test` argv/wrappers stay intact while 60 KiB inline scripts remain cleanly clipped.
const COMPACT_TEST_COMMAND_MAX_CHARS: usize = 4096;

fn is_compact_test_command(command: &[String]) -> bool {
    if command.windows(2).any(|w| {
        (w[0] == "cargo" && matches!(w[1].as_str(), "test" | "nextest" | "clippy"))
            || (w[0] == "go" && w[1] == "test")
    }) {
        return true;
    }
    if command.iter().any(|w| w.ends_with("scripts/land-tests")) {
        return true;
    }
    if let [shell, flags, script, ..] = command {
        if matches!(shell.rsplit('/').next(), Some("sh" | "bash"))
            && flags.starts_with('-')
            && flags.ends_with('c')
            && ["cargo test", "cargo nextest", "cargo clippy", "go test", "scripts/land-tests"]
                .iter()
                .any(|needle| script.contains(needle))
        {
            return true;
        }
    }
    false
}

fn compact_command_max_chars(command: &[String]) -> usize {
    if is_compact_test_command(command) {
        COMPACT_TEST_COMMAND_MAX_CHARS
    } else {
        COMPACT_COMMAND_MAX_CHARS
    }
}

fn truncate_compact_command(command: &[String], max_chars: usize) -> (Vec<String>, bool) {
    let mut remaining = max_chars;
    let mut out = Vec::new();
    let mut truncated = false;
    for arg in command {
        if remaining == 0 {
            truncated = true;
            break;
        }
        let count = arg.chars().count();
        if count <= remaining {
            out.push(arg.clone());
            remaining -= count;
        } else {
            out.push(arg.chars().take(remaining).collect());
            truncated = true;
            break;
        }
    }
    (out, truncated)
}

fn compact_job_doc(job: &JobRecord) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".to_owned(), json!(job.job_id));
    obj.insert("job_id".to_owned(), json!(job.job_id));
    obj.insert("project".to_owned(), json!(job.project));
    obj.insert("repo".to_owned(), json!(job.repo));
    obj.insert("state".to_owned(), json!(job.state));
    obj.insert("terminal".to_owned(), Value::Bool(job.state.is_terminal()));
    obj.insert("exit_code".to_owned(), json!(job.exit_code));
    if let Some(fc) = job.effective_failure_class() {
        obj.insert(FAILURE_CLASS_KEY.to_owned(), json!(fc.as_str()));
    }
    let reason = if job.state == JobState::Accepted {
        queued_reason(job).or_else(|| job.extra.get("reason").filter(|v| !v.is_null()).cloned())
    } else {
        job.extra.get("reason").filter(|v| !v.is_null()).cloned()
    };
    if let Some(r) = reason {
        obj.insert("reason".to_owned(), r);
    }
    obj.insert("kind".to_owned(), json!(RpcDispatcher::job_kind_str(job)));
    if let Some(tree) = job_tree(job) {
        obj.insert("tree".to_owned(), json!(tree));
    }
    obj.insert("created_ms".to_owned(), json!(job.created_ms));
    obj.insert("finished_ms".to_owned(), json!(job.finished_ms));
    let (cmd, cmd_truncated) = truncate_compact_command(&job.command, compact_command_max_chars(&job.command));
    obj.insert("command".to_owned(), json!(cmd));
    if cmd_truncated {
        obj.insert("command_truncated".to_owned(), Value::Bool(true));
    }
    for key in [
        "tests_ran",
        "test_summary",
        crate::reds_first::AGAIN_KEY,
        crate::engine::log_says::RED_TESTS_KEY,
        crate::engine::log_says::CLIPPY_WARNINGS_KEY,
        "tests_of",
        "serves",
        crate::engine::overtaken::LANE_HEAD_KEY,
    ] {
        if let Some(v) = job.extra.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.to_owned(), v.clone());
        }
    }
    Value::Object(obj)
}

fn artifact_stream_max_bytes(config: &FabConfig) -> usize {
    usize::try_from(config.pack_max_bytes)
        .unwrap_or(config.max_raw_stream_bytes)
        .max(config.max_raw_stream_bytes)
}

fn collect_artifact_files(
    root: &std::path::Path,
    rel_prefix: &str,
    out: &mut Vec<(String, u32, Vec<u8>)>,
    total_bytes: &mut usize,
    max_bytes: usize,
) -> Result<(), FabError> {
    let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .map_err(|e| FabError::internal(format!("read artifact dir: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| FabError::internal(format!("read artifact dir entry: {e}")))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            return Err(FabError::internal("artifact entry name is not valid UTF-8"));
        };
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| FabError::internal(format!("stat artifact entry '{name}': {e}")))?;
        let rel = if rel_prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            collect_artifact_files(&path, &rel, out, total_bytes, max_bytes)?;
        } else if ft.is_file() {
            // Judged by its size on disk, so a file past the bound never fills memory first.
            *total_bytes = total_bytes.saturating_add(usize::try_from(meta.len()).unwrap_or(usize::MAX));
            if *total_bytes > max_bytes {
                return Err(FabError::bad_request(
                    "artifact stream exceeds max_artifact_bytes",
                ));
            }
            let bytes = fleetd_infra::fs::read_regular(&path)
                .map_err(|e| FabError::internal(format!("read artifact '{rel}': {e}")))?;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                (meta.permissions().mode() & 0o777) | 0o600
            };
            #[cfg(not(unix))]
            let mode = 0o644u32;
            out.push((rel, mode, bytes));
        } else {
            return Err(FabError::internal(format!(
                "artifact entry '{rel}' is not a regular file or directory"
            )));
        }
    }
    Ok(())
}

/// The path rule of `job.artifacts` with `file`: it equals an entry of the manifest's files, byte for byte. It is compared,
/// never joined to a folder, so no spelling reaches outside; a refusal names the nearest entries.
fn manifest_entry(manifest: &[u8], file: &str) -> Result<(), FabError> {
    let doc: Value = serde_json::from_slice(manifest)?;
    let files = doc.get("files").and_then(Value::as_object).ok_or_else(|| FabError::internal("artifact manifest names no files"))?;
    if files.contains_key(file) {
        return Ok(());
    }
    if let Some(why) = doc.get("failed").and_then(Value::as_object).and_then(|failed| {
        failed.get(file).or_else(|| {
            failed
                .iter()
                .find(|(k, _)| file.strip_prefix(k.as_str()).is_some_and(|r| r.starts_with('/')))
                .map(|(_, v)| v)
        })
    }).and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Err(FabError::not_found(format!("'{file}' is not a file among this job's artifacts: {why}")));
    }
    let name = |p: &str| p.rsplit('/').find(|part| !part.is_empty()).unwrap_or_default().to_owned();
    let mut near: Vec<&str> = files.keys().map(String::as_str).collect();
    near.sort_by_key(|p| (name(p) != name(file), std::cmp::Reverse(p.bytes().zip(file.bytes()).take_while(|(a, b)| a == b).count())));
    near.truncate(5);
    let near = if near.is_empty() { "it holds no file".to_owned() } else { format!("nearest of {}: {}", files.len(), near.join(", ")) };
    Err(FabError::not_found(format!("'{file}' is not a file among this job's artifacts; {near}")))
}

/// `tree/<file>` of this fabd's own copy, as the archive entry it is in a whole delivery. A link anywhere on the way is refused.
fn read_artifact_file(tree: &std::path::Path, file: &str, total_bytes: &mut usize, max_bytes: usize) -> Result<(String, u32, Vec<u8>), FabError> {
    let unreadable = |e: std::io::Error| FabError::internal(format!("read artifact '{file}': {e}"));
    let path = tree.join(file);
    if path.canonicalize().map_err(unreadable)? != tree.canonicalize().map_err(unreadable)?.join(file) {
        return Err(FabError::internal(format!("artifact entry '{file}' is reached through a link")));
    }
    let meta = std::fs::symlink_metadata(&path).map_err(unreadable)?;
    *total_bytes = total_bytes.saturating_add(usize::try_from(meta.len()).unwrap_or(usize::MAX));
    if !meta.is_file() || *total_bytes > max_bytes {
        return Err(FabError::bad_request("artifact is not a regular file within max_artifact_bytes"));
    }
    #[cfg(unix)]
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777 | 0o600;
    #[cfg(not(unix))]
    let mode = 0o644u32;
    let bytes = fleetd_infra::fs::read_regular(&path).map_err(unreadable)?;
    Ok((format!("./tree/{file}"), mode, bytes))
}

fn build_ustar_archive(
    entries: &[(String, u32, Vec<u8>)],
    max_bytes: usize,
) -> Result<Vec<u8>, FabError> {
    let mut out = Vec::new();
    for (name, mode, body) in entries {
        let mut hdr = [0u8; 512];
        let name_bytes = name.as_bytes();
        if name_bytes.len() <= 100 {
            hdr[..name_bytes.len()].copy_from_slice(name_bytes);
        } else {
            let split = name_bytes[..name_bytes.len().min(156)]
                .iter()
                .rposition(|&b| b == b'/')
                .filter(|&i| (1..=155).contains(&i) && name_bytes.len() - i - 1 <= 100);
            let Some(idx) = split else {
                return Err(FabError::bad_request(format!(
                    "artifact path '{name}' exceeds ustar header limit"
                )));
            };
            hdr[345..345 + idx].copy_from_slice(&name_bytes[..idx]);
            let rest = &name_bytes[idx + 1..];
            hdr[..rest.len()].copy_from_slice(rest);
        }
        let mode_oct = format!("{:07o}\0", mode & 0o7777);
        hdr[100..108].copy_from_slice(mode_oct.as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", body.len());
        if size_oct.len() != 12 {
            return Err(FabError::bad_request(
                "artifact file exceeds ustar size limit",
            ));
        }
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        hdr[329..337].copy_from_slice(b"0000000\0");
        hdr[337..345].copy_from_slice(b"0000000\0");
        let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let chksum = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(chksum.as_bytes());

        let padded_body = body.len().next_multiple_of(512);
        if out
            .len()
            .saturating_add(512)
            .saturating_add(padded_body)
            .saturating_add(1024)
            > max_bytes
        {
            return Err(FabError::bad_request(
                "artifact stream exceeds max_artifact_bytes",
            ));
        }
        out.extend_from_slice(&hdr);
        out.extend_from_slice(body);
        if padded_body > body.len() {
            out.resize(out.len() + (padded_body - body.len()), 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn decode_payload_bytes(params: &Value) -> Result<Vec<u8>, FabError> {
    if let Some(hex) = params.get("data_hex").and_then(Value::as_str) {
        return fleetd_infra::crypto::hex_decode_lower(hex)
            .ok_or_else(|| FabError::bad_request("invalid lowercase hex in 'data_hex'"));
    }
    if let Some(text) = params.get("data_utf8").and_then(Value::as_str) {
        return Ok(text.as_bytes().to_vec());
    }
    Err(FabError::bad_request(
        "expected 'data_hex' or 'data_utf8' payload field",
    ))
}

fn fmt_age_s(secs: u64) -> String {
    if secs >= 3600 { format!("{}h", secs / 3600) } else if secs >= 60 { format!("{}m", secs / 60) } else { format!("{secs}s") }
}

/// Drop everything the store keeps of a node: its record, its holds and its bookings.
pub(crate) fn forget_node(snap: &mut crate::store::StoreSnapshot, host: &str) -> Option<crate::store::NodeHold> {
    snap.nodes.remove(host);
    let hold = snap.node_holds.remove(host);
    snap.red_holds.remove(host);
    snap.drive_wear.remove(host);
    snap.bookings.remove_host(host);
    snap.displaced_bookings.remove_host(host);
    hold
}

pub(crate) fn enrol_refusal(cfg: &FabConfig, host: &str, executor: Option<&str>) -> Option<String> {
    use fleetd_infra::device_map;
    let path = cfg.fleet_settings.as_deref()?;
    // The console runs beside the `local` node and reads its own requests apart (fab_share::worker_names).
    if host == "local" && executor == Some("local") { return None; }
    // A lent machine that is on no tailnet is no device the console could meet (its count of workers leaves it out too).
    if executor == Some(crate::lent::EXECUTOR) && cfg.node_contact.lent(host).is_some_and(|row| !row.tailnet) { return None; }
    let refused = |why: String| Some(format!("node {host} is not enrolled: {why}"));
    let raw = match fleetd_infra::fs::read_regular(path) {
        Ok(raw) => fleetd_infra::json::decode(&raw).ok().and_then(|v: Value| v.as_object().cloned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(serde_json::Map::new()),
        Err(_) => None,
    };
    let Some(raw) = raw else { return refused(format!("{} does not read as settings, so its device is unknown", path.display())); };
    let mut settings = fleetd_infra::settings_until::until_view(&raw, now_ms() as f64 / 1000.0);
    fleetd_infra::settings_keyed::merge_shipped(
        &mut settings,
        fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json")),
    );
    let none = json!([]);
    let Some(pairs) = device_map::pairs(settings.get(device_map::KEY).or(Some(&none))) else {
        return refused(format!("{} holds a malformed or repeated entry; correct it first (fleet settings get {})", device_map::KEY, device_map::KEY));
    };
    if device_map::states(&pairs, host) { return None; }
    refused(format!("{} does not state its device. State it: {}", device_map::KEY, device_map::supply(&pairs, host)))
}

#[cfg(test)]
mod auth_policy_tests {
    //! Authority-only fixtures: no sockets, command execution, or file-backed store.
    use super::*;
    use crate::store::{AuditEntry, StoreSnapshot};
    use crate::ErrorCode;

    struct MemoryStore(StoreSnapshot);

    impl FabStore for MemoryStore {
        fn writer_epoch(&self) -> u64 { self.0.writer_epoch }
        fn writer_instance(&self) -> &str { &self.0.writer_instance }
        fn snapshot(&self) -> &StoreSnapshot { &self.0 }
        fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.0 }
        fn commit(&mut self) -> Result<(), FabError> { Ok(()) }
        fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<AuditEntry, FabError> {
            panic!("a policy check must not record an effect");
        }
        fn verify_audit_chain(&self) -> Result<u64, FabError> { Ok(0) }
    }

    fn fixture() -> MemoryStore {
        let mut snapshot = StoreSnapshot::new("fixture", 1, "fixture".into());
        let mut reader = snapshot.principals["root"].clone();
        reader.name = "reader".into();
        reader.domain_admin = false;
        snapshot.principals.insert(reader.name.clone(), reader);
        MemoryStore(snapshot)
    }

    fn key(text: &str) -> PrincipalKey {
        PrincipalKey {
            key_id: "fixture-key".into(),
            public_key_hex: text.into(),
            revoked: false,
            added_ms: 0,
            extra: BTreeMap::new(),
        }
    }

    fn digest() -> PrincipalToken {
        PrincipalToken {
            token_id: "fixture-token".into(),
            token_sha256: "fixture-digest".into(),
            revoked: false,
            added_ms: 0,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn signing_bindings_reject_duplicates_in_both_supported_ed25519_encodings() {
        let mut store = fixture();
        let hex = "00".repeat(32);
        let ssh = format!("AAAAC3NzaC1lZDI1NTE5AAAAI{}", "A".repeat(43));
        let ssh = format!("ssh-ed25519 {ssh} fixture-comment");
        store.0.bind_signing_key("reader", key(&hex)).unwrap();
        assert_eq!(store.principal_for_key(&hex).unwrap().name, "reader");
        assert!(store.0.bind_signing_key("root", key(&ssh)).is_err());
        assert!(store.0.bind_signing_key("reader", key(&hex)).is_err());
        assert!(store.0.principals["root"].keys.is_empty());

        let mut inactive = key(&ssh);
        inactive.revoked = true;
        store.0.principals.get_mut("root").unwrap().keys.push(inactive);
        assert!(store.principal_for_key(&hex).is_none());
        assert!(store.principal_for_key(&ssh).is_none());
    }

    #[test]
    fn bearer_requires_an_unambiguous_active_admin_binding() {
        let mut store = fixture();
        store.0.bind_bearer("root", digest()).unwrap();
        assert_eq!(store.principal_for_token_sha256("fixture-digest").unwrap().name, "root");
        assert!(store.0.bind_bearer("reader", digest()).is_err());
        assert!(store.0.principals["reader"].tokens.is_empty());

        let root = store.0.principals.get_mut("root").unwrap();
        root.domain_admin = false;
        assert!(store.principal_for_token_sha256("fixture-digest").is_none());
        store.0.principals.get_mut("root").unwrap().domain_admin = true;
        store.0.principals.get_mut("reader").unwrap().tokens.push(digest());
        assert!(store.principal_for_token_sha256("fixture-digest").is_none());
    }

    fn grant(cap: &str) -> Grant {
        Grant {
            id: cap.into(),
            principal: "reader".into(),
            capability: cap.into(),
            project: Some("project-a".into()),
            repo: Some("repo-a".into()),
            granted_by: "root".into(),
            shared: false,
            revoked: false,
            created_ms: 0,
            extra: BTreeMap::new(),
        }
    }

    fn job() -> JobRecord {
        JobRecord {
            job_id: "fixture-job".into(),
            project: "project-a".into(),
            repo: "repo-a".into(),
            submitted_by: "root".into(),
            command: Vec::new(),
            workdir: None,
            env: BTreeMap::new(),
            state: JobState::Cancelled,
            min_cores: 1,
            max_cores: 1,
            allocated_cores: 0,
            pin_host: None,
            strict: false,
            exclude_hosts: Vec::new(),
            land_priority: false,
            priority: crate::DEFAULT_JOB_PRIORITY.into(),
            scratch_bytes: 0,
            assigned_host: None,
            current_attempt_id: None,
            attempt_count: 0,
            exit_code: None,
            log_path: None,
            artifacts: Vec::new(),
            created_ms: 0,
            queued_ms: 0,
            deadline_ms: None,
            timeout_secs: 0,
            requeue_count: 0,
            reserved_cpus: Vec::new(),
            updated_ms: 0,
            finished_ms: None,
            displaced_by: None,
            expected_wall_ms: None,
            revision: 1,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn scoped_receipts_replay_only_while_the_original_grant_stands() {
        let policy = PolicyEngine::new(FabConfig::default());
        let mut store = fixture();
        let job = job();
        store.0.jobs.insert(job.job_id.clone(), job);
        let by_job = json!({"job_id": "fixture-job", "project": "project-a"});
        let by_submit = json!({"project": "project-a", "repo": "repo-a"});
        for (op, cap, params) in [
            ("job.submit", "job.submit", &by_submit),
            ("job.cancel", "job.cancel", &by_job),
            ("job.resize", "job.cancel", &by_job),
            ("job.priority", "job.submit", &by_job),
        ] {
            store.0.grants = vec![grant(cap)];
            let proof = |store: &MemoryStore, hash| {
                RpcDispatcher::authorized_receipt(
                    store, &policy, "reader", op, params, "test-key", hash,
                )
            };
            assert!(matches!(proof(&store, "same"), Ok(ReceiptMatch::New)));
            let value = json!("held-result");
            store.record_receipt("reader", op, "test-key", "same", value.clone()).unwrap();
            assert!(matches!(proof(&store, "same"), Ok(ReceiptMatch::Replay(v)) if v == value));
            assert!(matches!(proof(&store, "different"), Ok(ReceiptMatch::Conflict { .. })));
            store.0.grants[0].revoked = true;
            assert_eq!(proof(&store, "same").unwrap_err().code, ErrorCode::Forbidden);
            assert_eq!(proof(&store, "different").unwrap_err().code, ErrorCode::Forbidden);
            assert!(store.0.principals["reader"].active);
        }
        assert_eq!(store.0.receipts.len(), 4);
    }

    #[test]
    fn job_scope_uses_stored_repo_and_distinct_capability() {
        let policy = PolicyEngine::new(FabConfig::default());
        let mut store = fixture();
        let job = job();
        store.0.jobs.insert(job.job_id.clone(), job);
        let mut other = grant("job.cancel");
        other.repo = Some("repo-b".into());
        store.0.grants = vec![other, grant("job.read")];
        assert_eq!(
            policy.authorize_job(&store, "reader", "job.read", "fixture-job", None).unwrap_err().code,
            ErrorCode::Forbidden
        );
        assert!(policy.authorize_job(&store, "reader", "job.read", "fixture-job", Some("project-a")).is_ok());
        assert_eq!(
            policy.authorize_job(&store, "reader", "job.read", "fixture-job", Some("project-b")).unwrap_err().code,
            ErrorCode::Forbidden
        );
        assert_eq!(
            policy.authorize_job(&store, "reader", "job.cancel", "fixture-job", Some("project-a")).unwrap_err().code,
            ErrorCode::Forbidden
        );
    }

    #[test]
    fn ustar_archive_preserves_exec_mode_and_pack_max_bytes_exceeds_256_mib() {
        let cfg = FabConfig::default();
        let cap = artifact_stream_max_bytes(&cfg);
        assert!(
            cap > 256 * 1024 * 1024,
            "artifact stream cap must exceed 256 MiB for large bundles, got {cap}"
        );
        assert_eq!(cap, usize::try_from(cfg.pack_max_bytes).unwrap_or(cfg.max_raw_stream_bytes).max(cfg.max_raw_stream_bytes));

        let entries = vec![
            ("./.fabd-artifacts.json".to_owned(), 0o644, b"{}".to_vec()),
            ("./tree/bin/fleetd".to_owned(), 0o755, b"#!/bin/sh\n".to_vec()),
        ];
        let tar = build_ustar_archive(&entries, cap).expect("build ustar");
        assert_eq!(&tar[100..108], b"0000644\0", "manifest mode must be 0644");
        // First entry is 512 header + 512 padded body = 1024 bytes offset for second entry header.
        let second_hdr = &tar[1024..1536];
        assert_eq!(&second_hdr[100..108], b"0000755\0", "executable artifact must preserve 0755 mode");
    }
}

#[cfg(test)]
mod submit_selector_parity_tests {
    use super::*;
    use crate::store::{AuditEntry, Project, StoreSnapshot};
    use crate::ErrorCode;

    struct MemoryStore(StoreSnapshot);

    impl FabStore for MemoryStore {
        fn writer_epoch(&self) -> u64 { self.0.writer_epoch }
        fn writer_instance(&self) -> &str { &self.0.writer_instance }
        fn snapshot(&self) -> &StoreSnapshot { &self.0 }
        fn snapshot_mut(&mut self) -> &mut StoreSnapshot { &mut self.0 }
        fn commit(&mut self) -> Result<(), FabError> { Ok(()) }
        fn append_audit(&mut self, _: &str, _: &str, _: &str) -> Result<AuditEntry, FabError> { panic!("no effect here") }
        fn verify_audit_chain(&self) -> Result<u64, FabError> { Ok(0) }
    }

    fn submit(extra: Value) -> Result<SubmitRequest, FabError> {
        let mut params = json!({"project": "demo", "repo": "repo", "argv": ["true"], "resources": {"cpu_millicores": 8000, "cpu_min_millicores": 2000}});
        for (k, v) in extra.as_object().unwrap() { params[k] = v.clone(); }
        RpcDispatcher::parse_submit_request(&params)
    }

    #[test]
    fn exact_reason_places_all_or_nothing_and_is_validated() {
        let req = submit(json!({"cores_exact": "  bench needs 8  "})).unwrap();
        assert_eq!((req.min_cores, req.max_cores), (Some(8), Some(8)), "an exact ask drops its least");
        assert_eq!(req.extra["cores_exact"], json!("bench needs 8"));
        assert!(req.extra["resources"].get("cpu_min_millicores").is_none());
        let flat = submit(json!({"min_cores": 2, "max_cores": 8, "cores_exact": "bench needs 8"})).unwrap();
        assert_eq!((flat.min_cores, flat.max_cores), (Some(8), Some(8)), "a flat minimum is also dropped");
        let loose = submit(json!({})).unwrap();
        assert_eq!((loose.min_cores, loose.max_cores), (Some(2), Some(8)));
        let plain = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo", "argv": ["true"], "resources": {"cpu_millicores": 8000}})).unwrap();
        assert_eq!((plain.min_cores, plain.max_cores), (None, Some(8)), "a plain --cores 8 states no least");
        for bad in [json!(""), json!("   "), json!(true), json!("a\nb"), json!("left\u{2028}right"), json!("x".repeat(crate::STRICT_REASON_MAX + 1))] {
            let err = submit(json!({"cores_exact": bad})).unwrap_err();
            assert_eq!(err.code, ErrorCode::Invalid, "{bad}");
            assert!(err.message.starts_with("cores_exact must be the exact ask's reason: one printable line of 1 to 200"), "{}", err.message);
        }
    }

    #[test]
    fn focus_is_refused_never_run_unfocused() {
        let err = submit(json!({"focus": true})).unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        assert!(err.message.contains("focus requires land.select.kind=python-modules"), "{}", err.message);
        assert_eq!(submit(json!({"focus": "yes"})).unwrap_err().message, "focus must be boolean");
        assert!(submit(json!({"focus": false})).is_ok());
    }

    #[test]
    fn research_names_the_research_class_and_unknown_classes_are_refused() {
        assert_eq!(submit(json!({"priority": "research"})).unwrap().priority, "background");
        assert_eq!(submit(json!({"priority": "p0"})).unwrap().priority, "p0");
        assert_eq!(submit(json!({})).unwrap().priority, "normal");
        let err = submit(json!({"priority": "urgent"})).unwrap_err();
        assert_eq!(err.code, ErrorCode::Invalid);
        assert_eq!(err.message, "priority must name one of p0, normal, background");
    }

    #[test]
    fn a_bare_suite_takes_its_suites_kind_and_argv() {
        let mut snapshot = StoreSnapshot::new("fixture", 1, "fixture".into());
        snapshot.projects.insert("demo".into(), Project { name: "demo".into(), description: String::new(), created_ms: 0,
            extra: [(crate::kind_identity::PROJECT_CONFIG_KEY.to_owned(), json!({"ci": {"default_suite": "default", "suites": {
                "default": {"kind": "TEST", "argv": null},
                "smoke": {"kind": "BUILD", "argv": ["make", "smoke"]},
            }}}))].into_iter().collect() });
        let store = MemoryStore(snapshot);
        let mut req = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo", "suite": "smoke"})).unwrap();
        RpcDispatcher::take_suite(&store, &mut req, 128).unwrap();
        assert_eq!(req.kind.as_deref(), Some("BUILD"));
        assert_eq!(req.extra.get("suite"), Some(&json!("smoke")));
        assert_eq!(req.command, vec!["make".to_owned(), "smoke".to_owned()]);
        let mut named = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo", "suite": "smoke", "argv": ["true"]})).unwrap();
        RpcDispatcher::take_suite(&store, &mut named, 128).unwrap();
        assert_eq!(named.command, vec!["true".to_owned()], "a named command stands over the suite's");
        let mut explicit = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo", "kind": "TEST", "suite": "smoke", "argv": ["true"]})).unwrap();
        RpcDispatcher::take_suite(&store, &mut explicit, 128).unwrap();
        assert_eq!(explicit.kind.as_deref(), Some("TEST"), "the valid suite does not override an explicit kind");
        let mut typo = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo", "kind": "TEST", "suite": "smkoe", "argv": ["true"]})).unwrap();
        assert!(RpcDispatcher::take_suite(&store, &mut typo, 128).unwrap_err().message.contains("UNKNOWN_SUITE: smkoe"));
        let mut too_long = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo", "suite": "smoke"})).unwrap();
        assert_eq!(RpcDispatcher::take_suite(&store, &mut too_long, 1).unwrap_err().code, ErrorCode::TooLarge);
        let mut bare = RpcDispatcher::parse_submit_request(&json!({"project": "demo", "repo": "repo"})).unwrap();
        RpcDispatcher::take_suite(&store, &mut bare, 128).unwrap();
        assert!(bare.command.is_empty(), "the shipped default suite carries no argv: the submit still refuses an empty command");
        assert_eq!(bare.extra.get("suite"), Some(&json!("default")));
        let mut unselected = RpcDispatcher::parse_submit_request(&json!({"project":"demo","repo":"repo","kind":"TEST","argv":["true"]})).unwrap();
        RpcDispatcher::take_suite(&store, &mut unselected, 128).unwrap();
        assert!(!unselected.extra.contains_key("suite"), "explicit kind and argv did not select a suite");
    }
}

#[cfg(test)]
mod effective_policy_tests {
    //! A readback of a placement change reads what fabd runs (capacity's fabd.policy and fabd.live), never what a file
    //! or a ledger says was written.
    use super::*;

    fn catalog_keys() -> &'static serde_json::Map<String, Value> {
        let text = fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fab.json"));
        fleetd_infra::json::compiled_in(text)["keys"].as_object().unwrap()
    }

    #[test]
    fn capacity_identifies_live_memory_and_scratch_admission_switches() {
        // A null live_read makes scripts/land report “Not credited” even when submit reads the override.
        let live = BTreeMap::from([
            ("placement.memory_ask_stands".to_owned(), json!(false)),
            ("placement.scratch_ask_stands".to_owned(), json!(false)),
            ("placement.scratch_unseen_floor".to_owned(), json!(true)),
        ]);
        let id = RpcDispatcher::service_identity(&FabConfig::default(), &live);
        assert_eq!(id["live_read"], json!({
            "placement.memory_ask_stands": true, "placement.scratch_ask_stands": true, "placement.scratch_unseen_floor": true,
        }));
    }

    /// A fab setting fabd has a parser for is read live, or its entry says `fabd_reads` start and `fab settings set` says so.
    /// danger: lost-data: client.keep_kinds was written with no word that the running fabd went on ending those jobs.
    #[test]
    fn no_fab_setting_waits_for_a_start_without_a_word() {
        let silent: Vec<&String> = catalog_keys().iter().filter(|(k, e)| e["fabd_reads"] != "start" && RpcDispatcher::reads_live(k) != Some(true)).filter(|(k, e)| {
            let mut cfg = FabConfig::default();
            crate::daemon::apply_site_setting(&mut cfg, k, e["default"].clone()).is_err() || !cfg.extra.contains_key(*k)
        }).map(|(k, _)| k).collect();
        assert!(silent.is_empty(), "fabd takes these as it starts, and nothing tells the one who sets them: {silent:?}");
        let twice: Vec<&&str> = READ_LIVE.iter().filter(|k| catalog_keys().contains_key(**k)).collect();
        assert!(twice.is_empty(), "the catalog says how fabd reads these: {twice:?}");
    }

    /// A live reader that falls back to the config this fabd started with needs its key in daemon::built_in, or a key put
    /// back to its default goes on with the old value; and the default named there is what a fresh config runs.
    /// danger: revert: a rollback of a fab setting answers that it is done and changes nothing until fabd restarts.
    #[test]
    fn every_live_setting_can_be_put_back_to_the_default() {
        let mut keys = BTreeSet::new();
        for src in [include_str!("server.rs"), include_str!("engine.rs"),
                    include_str!("engine/placement.rs"), include_str!("engine/placement/finish.rs")] {
            for part in src.split("settings.get(\"").skip(1) {
                let (key, rest) = part.split_once('"').unwrap();
                let reader = rest.split(';').next().unwrap().split("\n    }").next().unwrap().replace("config.extra", "").replace("config.data_dir", "");
                if reader.contains("config.") { keys.insert(key.to_owned()); }
            }
        }
        assert!(keys.len() > 15 && keys.contains("placement.gate_min_cores"), "the readers were not found: {keys:?}");
        let told_later: Vec<&String> = keys.iter().filter(|k| RpcDispatcher::reads_live(k) != Some(true)).collect();
        assert!(told_later.is_empty(), "read live, and config.set says they count from the next start (READ_LIVE): {told_later:?}");
        let groups = [include_str!("grant_release.rs"), include_str!("gate_calm.rs"), include_str!("placement_health.rs")];
        let named = groups.iter().flat_map(|src| src.split('"')).chain(READ_LIVE.iter().copied()).chain(catalog_keys().keys().map(String::as_str));
        let fresh = format!("{:?}", FabConfig::default());
        let runs = |key: &str, v: &Value| {
            let mut cfg = FabConfig::default();
            crate::daemon::apply_site_setting(&mut cfg, key, v.clone()).ok()?;
            let kept = cfg.extra.remove(key).is_some();
            cfg.policy_read.clear();
            Some((kept, format!("{cfg:?}") == fresh))
        };
        // A key the parser puts in a field of the config, read live: what this fabd started with is what the field holds.
        keys.extend(named.filter(|k| RpcDispatcher::reads_live(k) == Some(true) && *k != crate::engine::PIN_HOLD_OVERCOMMIT).filter(|k| {
            [json!(false), json!(true), json!(1), json!(2), json!(0.5)].iter().any(|v| runs(k, v) == Some((false, false)))
        }).map(str::to_owned));
        let missing: Vec<&String> = keys.iter().filter(|k| crate::daemon::built_in(k).is_none_or(|v| !runs(k, &v).is_some_and(|(_, same)| same))).collect();
        assert!(missing.is_empty(), "put back, these keep what fabd started with (daemon::built_in): {missing:?}");
    }

    #[test]
    fn capacity_says_the_scratch_seed_file_counts_from_the_next_start() {
        // boot_book is the only reader, and it runs at engine start: a set counts then, not now.
        assert_ne!(RpcDispatcher::reads_live(crate::engine::SCRATCH_SEED_FILE), Some(true));
    }

    #[test]
    fn capacity_says_every_retention_setting_is_read_live() {
        for key in crate::retention::KEYS { assert_eq!(RpcDispatcher::reads_live(key), Some(true), "{key}"); }
    }

    #[test]
    fn capacity_names_the_policy_fabd_started_with_and_its_live_sets_apart() {
        let mut cfg = FabConfig::default();
        let doc = json!({"domain_name": "d", "policy": {"placement.admit_overcommit_max": 2.5, "job.grant_release_margin": 2.0,
            "node.reboot_page_argv": ["page"], "placement.min_idle_pct": -1.0, "job.idle_claim_window_s": 60,
            "placement.admit_idle_floor_pct": 15.0, "placement.admit_overcommit_maxx": 9}, "service": {"job.busy_window_s": 120},
            "placement.gate_min_cores": 8});
        crate::daemon::apply_settings_doc(&mut cfg, &doc).unwrap();
        assert!((cfg.admit_overcommit_max - 2.5).abs() < 1e-9);
        let live: BTreeMap<String, Value> = [("placement.pack_first".to_owned(), json!(false)), ("ci.shell_compiler_use".to_owned(), json!("read")),
            ("job.grant_release_margin".to_owned(), json!(3.0)), ("placement.not_a_reader".to_owned(), json!(1))].into();
        let id = RpcDispatcher::service_identity(&cfg, &live);
        // What runs: a value its parser refused (min_idle_pct -1), a retired key (job.idle_claim_window_s) and one at its
        // default (admit_idle_floor_pct 15) read as the default, so they are absent; a key no parser names stays in extra,
        // where live readers look, so it shows.
        assert_eq!(id["policy"], json!({"job.busy_window_s": 120, "job.grant_release_margin": 2.0,
            "placement.admit_overcommit_max": 2.5, "placement.admit_overcommit_maxx": 9, "placement.gate_min_cores": 8}), "{id}");
        assert_eq!(id["live"], json!({"job.grant_release_margin": 3.0, "placement.not_a_reader": 1, "placement.pack_first": false}), "only the placement families are shown: {id}");
        assert_eq!(id["live_read"], json!({"job.grant_release_margin": true, "placement.not_a_reader": null, "placement.pack_first": true}),
            "a setting with a live reader says so; the rest is not known: {id}");
        // The digest is of the config, as before: naming what was read adds nothing to it.
        assert_eq!(id["policy_digest"], RpcDispatcher::service_identity(&cfg, &BTreeMap::new())["policy_digest"]);
        let mut at_default = FabConfig::default();
        crate::daemon::apply_settings_doc(&mut at_default, &json!({})).unwrap();
        assert_eq!(RpcDispatcher::service_identity(&at_default, &BTreeMap::new())["policy"], json!({}));
    }

    #[test]
    fn job_list_get_wait_and_status_carry_id_beside_job_id() {
        let dir = std::env::temp_dir().join(format!("fabd-job-id-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::sqlite_store::SqliteStore::initialize(&dir, "fab").unwrap();
        let svc = crate::FabService::open(FabConfig::for_dir(&dir)).unwrap();
        svc.dispatch("root", "admin.project.add", json!({"name": "p"})).unwrap();
        svc.dispatch("root", "admin.repo.add", json!({"project": "p", "name": "r"})).unwrap();
        svc.dispatch("root", "admin.principal.add", json!({"fleet": "staging", "name": "seat-a"})).unwrap();
        svc.dispatch("root", "admin.grant.add", json!({"principal": "seat-a", "project": "p", "capabilities": ["*"], "repos": ["r"]})).unwrap();
        let sub = svc.dispatch("seat-a", "job.submit", json!({
            "project": "p", "repo": "r", "command": ["true"], "key": "key-ended-1",
            "serves": {"seat": "fleet-demoxc-qwen-2", "lane": "lane/demo"}
        })).unwrap();
        let ended_id = sub["job"].as_str().unwrap().to_owned();
        svc.dispatch("seat-a", "job.cancel", json!({"project": "p", "job": &ended_id, "key": "key-cancel-1"})).unwrap();
        let sub_q = svc.dispatch("seat-a", "job.submit", json!({
            "project": "p", "repo": "r", "command": ["true"], "key": "key-queued-1",
            "placement": {"exclude_hosts": ["local"]},
            "serves": {"seat": "fleet-demoxc-qwen-2", "lane": "lane/wait"}
        })).unwrap();
        let queued_id = sub_q["job"].as_str().unwrap().to_owned();

        let listed = svc.dispatch("seat-a", "job.list", json!({"project": "p"})).unwrap();
        let rows = listed["jobs"].as_array().unwrap();
        let ended = rows.iter().find(|r| r["job_id"] == ended_id).expect("ended job in list");
        assert_eq!(ended["id"], json!(ended_id), "job.list must carry id beside job_id: {ended}");
        assert_eq!(ended["job_id"], json!(ended_id));

        // Two-call proof: take "id" from job.list and fetch job.log with it.
        let taken_id = ended["id"].as_str().unwrap();
        let log_reply = svc.dispatch("seat-a", "job.log", json!({"project": "p", "job": taken_id, "offset": 0})).unwrap();
        assert_eq!(log_reply["job_id"], json!(ended_id));

        let got = svc.dispatch("seat-a", "job.get", json!({"project": "p", "job": taken_id})).unwrap();
        assert_eq!((&got["job"]["id"], &got["job"]["job_id"]), (&json!(ended_id), &json!(ended_id)));

        let waited = svc.dispatch("seat-a", "job.wait", json!({"project": "p", "job": taken_id, "timeout_ms": 100})).unwrap();
        assert_eq!((&waited["job"]["id"], &waited["job"]["job_id"]), (&json!(ended_id), &json!(ended_id)));

        assert_eq!(ended[WRITTEN_BYTES_KEY], json!(null), "a job with no reading is null, not 0: {ended}");
        assert_eq!(got["job"][WRITTEN_BYTES_KEY], json!(null), "{got}");

        let st = svc.dispatch("seat-a", "status.read", json!({"project": "p", "live": false})).unwrap();
        let q = st["queued"].as_array().unwrap().iter().find(|r| r["job_id"] == queued_id).expect("queued row");
        assert_eq!((&q["id"], &q["job_id"]), (&json!(queued_id), &json!(queued_id)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_get_says_in_words_what_a_job_waited_for() {
        use crate::store::StoreSnapshot;
        let dir = std::env::temp_dir().join(format!("fabd-waited-line-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::sqlite_store::SqliteStore::initialize(&dir, "fab").unwrap();
        let svc = crate::FabService::open(FabConfig::for_dir(&dir)).unwrap();
        svc.dispatch("root", "admin.project.add", json!({"name": "p"})).unwrap();
        svc.dispatch("root", "admin.repo.add", json!({"project": "p", "name": "r"})).unwrap();
        svc.dispatch("root", "admin.principal.add", json!({"fleet": "staging", "name": "seat-a"})).unwrap();
        svc.dispatch("root", "admin.grant.add", json!({"principal": "seat-a", "project": "p", "capabilities": ["*"], "repos": ["r"]})).unwrap();
        let sub = svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": ["true"], "key": "key-waited-1"})).unwrap();
        let job_id = sub["job"].as_str().unwrap().to_owned();
        svc.dispatch("seat-a", "job.cancel", json!({"project": "p", "job": &job_id, "key": "key-waited-cancel-1"})).unwrap();
        let mut job = svc.store().lock().unwrap().snapshot().jobs.get(&job_id).cloned().expect("job");
        job.current_attempt_id = Some("att-w".into());
        job.finished_ms = Some(190_000);
        let mut snap = StoreSnapshot::new("p", 1, "test".into());
        snap.attempts.insert("att-w".into(), crate::store::AttemptRecord {
            attempt_id: "att-w".into(), job_id: job_id.clone(), attempt_num: 1, host: "local".to_owned(),
            cores: 2, state: JobState::Succeeded, exit_code: Some(0), reason: None, log_path: None,
            started_ms: 10_000, finished_ms: Some(190_000), extra: BTreeMap::new(),
        });
        // 180 s of wall: 41 s for a processor is over a tenth, and then every wait that is seen is said; 17 s is not.
        for (cpu, want) in [(41_000_000u64, json!("waited: processor 41 s, disk 12 s of 180 s")), (17_000_000, json!(null))] {
            job.extra.insert("terminal_resources".into(), json!({"memory_bytes": null, "scratch_bytes": null, "scratch_target": null,
                "unmetered": false, "hot_disk": null, "waited": {"cpu_usec": cpu, "io_usec": 12_000_000, "memory_usec": 7}}));
            let doc = job_doc_with_snapshot(&svc.engine(), &job, &snap);
            assert_eq!(doc["waited"], want, "{doc}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_answers_say_what_the_job_wrote() {
        use crate::store::StoreSnapshot;
        let dir = std::env::temp_dir().join(format!("fabd-written-bytes-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::sqlite_store::SqliteStore::initialize(&dir, "fab").unwrap();
        let svc = crate::FabService::open(FabConfig::for_dir(&dir)).unwrap();
        svc.dispatch("root", "admin.project.add", json!({"name": "p"})).unwrap();
        svc.dispatch("root", "admin.repo.add", json!({"project": "p", "name": "r"})).unwrap();
        svc.dispatch("root", "admin.principal.add", json!({"fleet": "staging", "name": "seat-a"})).unwrap();
        svc.dispatch("root", "admin.grant.add", json!({"principal": "seat-a", "project": "p", "capabilities": ["*"], "repos": ["r"]})).unwrap();
        let sub = svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": ["true"], "key": "key-written-1"})).unwrap();
        let job_id = sub["job"].as_str().unwrap().to_owned();
        svc.dispatch("seat-a", "job.cancel", json!({"project": "p", "job": &job_id, "key": "key-written-cancel-1"})).unwrap();

        // One attempt record as the store holds it, with the reading the watchdog took (`bytes`, or nothing).
        let attempt = |id: &str, num: u32, read: Option<u64>| {
            let mut extra = BTreeMap::from([("project".to_owned(), json!("p"))]);
            if let Some(b) = read {
                extra.insert(crate::write_rate::ATTEMPT_IO_KEY.into(),
                    json!({"device": "nvme0n1", "boot": "boot-1", "time_ms": 11_000, "bytes": b}));
            }
            crate::store::AttemptRecord {
                attempt_id: id.to_owned(), job_id: job_id.clone(), attempt_num: num, host: "local".to_owned(),
                cores: 2, state: JobState::Cancelled, exit_code: Some(0), reason: None, log_path: None,
                started_ms: 10_000, finished_ms: Some(20_000), extra,
            }
        };
        let job = svc.store().lock().unwrap().snapshot().jobs.get(&job_id).cloned().expect("job");
        let mut snap = StoreSnapshot::new("p", 1, "test".into());
        let doc_of = |snap: &StoreSnapshot| job_doc_with_snapshot(&svc.engine(), &job, snap);

        // One attempt with a reading: the attempt says its bytes, and the job the same.
        snap.attempts.insert("att-w-1".into(), attempt("att-w-1", 1, Some(4096)));
        let doc = doc_of(&snap);
        assert_eq!(doc["attempts"][0][WRITTEN_BYTES_KEY], json!(4096), "{doc}");
        assert_eq!(doc[WRITTEN_BYTES_KEY], json!(4096), "{doc}");

        // A second attempt, read at 904: the job sums what it has (5000); each attempt keeps its own.
        snap.attempts.insert("att-w-2".into(), attempt("att-w-2", 2, Some(904)));
        let doc = doc_of(&snap);
        let atts = doc["attempts"].as_array().unwrap();
        assert_eq!((atts[0][WRITTEN_BYTES_KEY].clone(), atts[1][WRITTEN_BYTES_KEY].clone()), (json!(4096), json!(904)), "{atts:?}");
        assert_eq!(doc[WRITTEN_BYTES_KEY], json!(5000), "{doc}");

        // A third attempt no node measured: its own is null, and the job still says the two it read (5000), never 0.
        snap.attempts.insert("att-w-3".into(), attempt("att-w-3", 3, None));
        let doc = doc_of(&snap);
        assert_eq!(doc["attempts"][2][WRITTEN_BYTES_KEY], json!(null), "{}", doc["attempts"]);
        assert_eq!(doc[WRITTEN_BYTES_KEY], json!(5000), "{doc}");

        // The same field on job.list's rows, so bytes per project are read off the list alone.
        let store = svc.store();
        let mut guard = store.lock().unwrap();
        let live = guard.snapshot_mut();
        live.jobs.insert(job_id.clone(), job.clone());
        for id in ["att-w-1", "att-w-2", "att-w-3"] {
            live.attempts.insert(id.to_owned(), snap.attempts[id].clone());
        }
        drop(guard);
        let listed = svc.dispatch("seat-a", "job.list", json!({"project": "p"})).unwrap();
        let row = listed["jobs"].as_array().unwrap().iter().find(|r| r["job_id"] == job_id).expect("job in list");
        assert_eq!(row[WRITTEN_BYTES_KEY], json!(5000), "{row}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_list_of_one_seat_lists_the_jobs_that_serve_it() {
        let dir = std::env::temp_dir().join(format!("fabd-list-seat-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::sqlite_store::SqliteStore::initialize(&dir, "fab").unwrap();
        let svc = crate::FabService::open(FabConfig::for_dir(&dir)).unwrap();
        svc.dispatch("root", "admin.project.add", json!({"name": "p"})).unwrap();
        svc.dispatch("root", "admin.repo.add", json!({"project": "p", "name": "r"})).unwrap();
        svc.dispatch("root", "admin.principal.add", json!({"fleet": "staging", "name": "seat-a"})).unwrap();
        svc.dispatch("root", "admin.grant.add", json!({"principal": "seat-a", "project": "p", "capabilities": ["*"], "repos": ["r"]})).unwrap();
        for (key, seat) in [("key-seat-one", "seat-one"), ("key-seat-two", "seat-two")] {
            svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": ["true"], "key": key, "serves": {"seat": seat}})).unwrap();
        }
        let listed = svc.dispatch("seat-a", "job.list", json!({"project": "p", "seat": "seat-one"})).unwrap();
        let rows = listed["jobs"].as_array().unwrap();
        assert!(rows.len() == 1 && rows[0]["serves"]["seat"] == json!("seat-one"), "only the jobs that serve seat-one: {listed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_job_doc_truncates_non_ascii_command_and_project_tree_list_crosses_seats() {
        let dir = std::env::temp_dir().join(format!("fabd-compact-tree-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::sqlite_store::SqliteStore::initialize(&dir, "fab").unwrap();
        let svc = crate::FabService::open(FabConfig::for_dir(&dir)).unwrap();
        svc.dispatch("root", "admin.project.add", json!({"name": "p"})).unwrap();
        svc.dispatch("root", "admin.repo.add", json!({"project": "p", "name": "r"})).unwrap();
        for seat in ["seat-a", "seat-b"] {
            svc.dispatch("root", "admin.principal.add", json!({"fleet": "staging", "name": seat})).unwrap();
            svc.dispatch("root", "admin.grant.add", json!({"principal": seat, "project": "p", "capabilities": ["*"], "repos": ["r"]})).unwrap();
        }
        let tree = "e31218a721a4b09b67b8e32e633db8e2dc584eca";
        let long_non_ascii = format!("echo {}", "日本語🚀".repeat(150));
        let sub = svc.dispatch("seat-a", "job.submit", json!({
            "project": "p", "repo": "r",
            "command": ["bash", "-c", &long_non_ascii],
            "key": "key-compact-utf8-1"
        })).unwrap();
        let job_id = sub["job"].as_str().unwrap().to_owned();
        svc.store().lock().unwrap().snapshot_mut().jobs.get_mut(&job_id).unwrap()
            .extra.insert("tree".to_owned(), json!(tree));

        // Project-scoped tree+compact list by another seat (seat-b) sees seat-a's job and safely cuts non-test command at <=300 chars.
        let listed = svc.dispatch("seat-b", "job.list", json!({
            "project": "p", "tree": tree, "compact": true
        })).unwrap();
        assert_eq!(listed["filters"]["tree"], json!(tree));
        assert_eq!(listed["filters"]["compact"], json!(true));
        let rows = listed["jobs"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "seat-b must see seat-a's job on exact tree in same project: {listed}");
        assert_eq!(rows[0]["job_id"], json!(job_id));
        let cmd: Vec<&str> = rows[0]["command"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let total_chars: usize = cmd.iter().map(|s| s.chars().count()).sum();
        assert_eq!(total_chars, super::COMPACT_COMMAND_MAX_CHARS, "command must be truncated to 300 chars: {cmd:?}");
        assert_eq!(rows[0]["command_truncated"], json!(true));
        assert_eq!(cmd[0], "bash");
        assert_eq!(cmd[1], "-c");
        assert!(cmd[2].starts_with("echo 日本語🚀"));

        // Long (>300 chars) multi-test `--exact` cargo/go commands stay untruncated up to 4096 chars and carry `red_tests`,
        // while 60 KB test wrapper scripts are still clipped cleanly at 4096 chars.
        let long_exact: Vec<String> = [
            "cargo", "test", "--manifest-path", "rust/Cargo.toml", "-p", "fleetd-fab", "--test", "suite", "--", "--exact",
            "remote_node_runner::very_long_test_name_alpha_one_two_three",
            "remote_node_runner::very_long_test_name_beta_four_five_six",
            "remote_node_runner::very_long_test_name_gamma_seven_eight_nine",
            "remote_node_runner::very_long_test_name_delta_ten_eleven_twelve",
            "remote_node_runner::very_long_test_name_epsilon_thirteen_fourteen",
        ].into_iter().map(str::to_owned).collect();
        let exact_id = svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": long_exact, "key": "key-long-exact"})).unwrap()["job"].as_str().unwrap().to_owned();
        let big_test_id = svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": ["bash", "-c", format!("cargo test -p fleetd-fab\n{}", "x".repeat(60_000))], "key": "key-big-test"})).unwrap()["job"].as_str().unwrap().to_owned();
        {
            let store = svc.store();
            let mut st = store.lock().unwrap();
            let j = st.snapshot_mut().jobs.get_mut(&exact_id).unwrap();
            j.extra.insert("lane_head".into(), json!({"lane": "lane/exact", "head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
            j.extra.insert("red_tests".into(), json!([{"runner": "go", "package": "fleet/checks", "test": "TestX"}]));
            st.snapshot_mut().jobs.get_mut(&big_test_id).unwrap()
                .extra.insert("lane_head".into(), json!({"lane": "lane/exact", "head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
        }
        let exact_rows = svc.dispatch("seat-b", "job.list", json!({"project": "p", "lane": "lane/exact", "compact": true})).unwrap()["jobs"].as_array().unwrap().clone();
        let exact_doc = exact_rows.iter().find(|r| r["job_id"] == exact_id).unwrap();
        assert_eq!((exact_doc.get("command_truncated"), &exact_doc["command"], &exact_doc["red_tests"]),
            (None, &json!(long_exact), &json!([{"runner": "go", "package": "fleet/checks", "test": "TestX"}])));
        let big_doc = exact_rows.iter().find(|r| r["job_id"] == big_test_id).unwrap();
        let big_chars: usize = big_doc["command"].as_array().unwrap().iter().filter_map(Value::as_str).map(|s| s.chars().count()).sum();
        assert_eq!((&big_doc["command_truncated"], big_chars), (&json!(true), super::COMPACT_TEST_COMMAND_MAX_CHARS));
        let clippy_cmd = vec![
            "bash", "-c", "timeout \"$3\" cargo clippy --manifest-path \"$1\" -p \"$2\" --no-deps --all-targets --offline --locked --message-format=json -- \"${@:4}\" 2>/dev/null | grep -F compiler-message; exit \"${PIPESTATUS[0]}\"",
            "clippy", "rust/crates/fleetd-source-checks/Cargo.toml", "fleetd-source-checks", "600", "-D", "warnings",
        ];
        let clip_id = svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": clippy_cmd, "key": "key-clippy-compact"})).unwrap()["job"].as_str().unwrap().to_owned();
        {
            let store = svc.store();
            let mut st = store.lock().unwrap();
            let j = st.snapshot_mut().jobs.get_mut(&clip_id).unwrap();
            j.extra.insert("lane_head".into(), json!({"lane": "lane/exact", "head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
            j.extra.insert("clippy_warnings".into(), json!([{"file": "crates/fleetd-source-checks/src/lib.rs", "line": 7, "code": "clippy::needless_return"}]));
        }
        let clip_rows = svc.dispatch("seat-b", "job.list", json!({"project": "p", "lane": "lane/exact", "compact": true})).unwrap()["jobs"].as_array().unwrap().clone();
        let clip_doc = clip_rows.iter().find(|r| r["job_id"] == clip_id).unwrap();
        assert_eq!((clip_doc.get("command_truncated"), &clip_doc["command"], &clip_doc["clippy_warnings"]),
            (None, &json!(clippy_cmd), &json!([{"file": "crates/fleetd-source-checks/src/lib.rs", "line": 7, "code": "clippy::needless_return"}])));

        // Lane filter matches lane_head.lane and serves.lane (stripping ~N), excludes other lanes, and compact carries lane_head.
        let put = |key: &str, field: &str, val: Value| {
            let id = svc.dispatch("seat-a", "job.submit", json!({"project": "p", "repo": "r", "command": ["true"], "key": key})).unwrap()["job"].as_str().unwrap().to_owned();
            svc.store().lock().unwrap().snapshot_mut().jobs.get_mut(&id).unwrap().extra.insert(field.into(), val);
            id
        };
        svc.store().lock().unwrap().snapshot_mut().jobs.get_mut(&job_id).unwrap()
            .extra.insert("lane_head".into(), json!({"lane": "lane/demo", "head": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
        let _other = put("key-other", "lane_head", json!({"lane": "lane/other", "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}));
        let serves_id = put("key-serves", "serves", json!({"lane": "lane/demo~3", "seat": "seat-a"}));
        let by_lane = svc.dispatch("seat-b", "job.list", json!({"project": "p", "lane": "lane/demo~2", "compact": true})).unwrap();
        let lane_rows = by_lane["jobs"].as_array().unwrap();
        let ids: Vec<&str> = lane_rows.iter().filter_map(|r| r["job_id"].as_str()).collect();
        assert_eq!((&by_lane["filters"]["lane"], lane_rows.len(), ids.contains(&job_id.as_str()), ids.contains(&serves_id.as_str())), (&json!("lane/demo"), 2, true, true));
        assert_eq!(lane_rows.iter().find(|r| r["job_id"] == job_id).unwrap()["lane_head"]["lane"], json!("lane/demo"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod writes_under_way_tests {
    use super::WritesUnderWay;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_write_waits_for_its_own_key_and_for_no_other() {
        let all = WritesUnderWay::default();
        let (said, heard) = mpsc::channel();
        std::thread::scope(|scope| {
            let first = all.enter("root/job.submit/a".into());
            for key in ["a", "b"] {
                let (all, said) = (&all, said.clone());
                scope.spawn(move || {
                    let _mine = all.enter(format!("root/job.submit/{key}"));
                    said.send(key).unwrap();
                });
            }
            assert_eq!(heard.recv_timeout(Duration::from_secs(30)), Ok("b"), "another key's write waited");
            assert!(heard.try_recv().is_err(), "the same key's second call ran beside the first");
            drop(first);
            assert_eq!(heard.recv_timeout(Duration::from_secs(30)), Ok("a"));
        });
    }

    #[test]
    fn manifest_entry_names_the_collection_failure_reason_for_a_refused_file() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "files": {},
            "failed": {
                "target/release/cv": "older file from an earlier build in the kept build folder; this job was cancelled and did not write it",
                "target/release": "older file from an earlier build in the kept build folder; this job failed (exit 1) and did not write it"
            }
        }))
        .unwrap();
        let err = super::manifest_entry(&raw, "target/release/cv").unwrap_err();
        assert!(err.message.contains("earlier build") && err.message.contains("cancelled"), "{}", err.message);
        let dir_err = super::manifest_entry(&raw, "target/release/other").unwrap_err();
        assert!(dir_err.message.contains("earlier build") && dir_err.message.contains("failed"), "{}", dir_err.message);
    }

    fn input_drop_fixture(tag: &str, ssh_script: &str, projects: &[(&str, &str)]) -> (std::path::PathBuf, std::path::PathBuf, crate::FabService) {
        use std::os::unix::fs::PermissionsExt;
        let nonce = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let dir = std::env::temp_dir().join(format!("fabd-input-drop-{tag}-{nonce}"));
        let _ = std::fs::remove_dir_all(&dir);
        let (state_dir, node_root, bin_dir) = (dir.join("state"), dir.join("node-root"), dir.join("bin"));
        for d in [&state_dir, &node_root, &bin_dir] { std::fs::create_dir_all(d).unwrap(); }
        let fake_ssh = bin_dir.join("ssh");
        std::fs::write(&fake_ssh, ssh_script).unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();

        crate::sqlite_store::SqliteStore::initialize(&state_dir, "fab").unwrap();
        let mut cfg = crate::FabConfig::for_dir(&state_dir);
        cfg.refuse_unplaceable = false;
        cfg.extra.insert("executors".into(), serde_json::json!({"nodes": {"driver": "node-runner", "node_root": node_root.to_string_lossy(), "ssh": [fake_ssh.to_string_lossy()]},
            "mac": {"driver": "visit", "host": "lent-mac", "os": "darwin", "command": ["/bin/false"]}}));
        let svc = crate::FabService::open(cfg).unwrap();
        svc.dispatch("root", "admin.principal.add", serde_json::json!({"fleet": "staging", "name": "seat-a"})).unwrap();
        svc.dispatch("root", "node.register", serde_json::json!({"host": "box-a", "executor": "nodes", "total_cores": 4})).unwrap();
        svc.dispatch("root", "node.register", serde_json::json!({"host": "lent-mac", "executor": "mac", "total_cores": 1})).unwrap();
        for &(p, r) in projects {
            svc.dispatch("root", "admin.project.add", serde_json::json!({"name": p})).unwrap();
            svc.dispatch("root", "admin.repo.add", serde_json::json!({"project": p, "name": r})).unwrap();
            svc.dispatch("root", "admin.grant.add", serde_json::json!({"principal": "seat-a", "project": p, "capabilities": ["*"], "repos": [r]})).unwrap();
        }
        (dir, node_root, svc)
    }

    // danger: secret: input.drop must refuse active holds and remove ended input from both hub and remote nodes.
    #[test]
    fn op_input_drop_refuses_live_job_and_drops_ended_input_on_hub_and_node() {
        let ssh = "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o|-F|-p|-i|-l) shift 2;; -*) shift;; *) shift; break;; esac; done\nexec sh -c \"$*\"\n";
        let (dir, node_root, svc) = input_drop_fixture("hold", ssh, &[("p", "r")]);

        let body = b"private-test-input\n";
        let blob_sha = fleetd_infra::crypto::sha256_hex(body);
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({"format": crate::sources::INPUT_MANIFEST_FORMAT, "entries": [["secret.txt", "file", 0o644, blob_sha, body.len()]]})).unwrap();
        let manifest_sha = fleetd_infra::crypto::sha256_hex(&manifest_bytes);
        svc.dispatch_with_raw("seat-a", "input.manifest", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha, "size": manifest_bytes.len()}), Some(manifest_bytes)).unwrap();
        svc.dispatch_with_raw("seat-a", "input.blobs", serde_json::json!({"project": "p", "repo": "r", "blobs": [[&blob_sha, body.len()]]}), Some(body.to_vec())).unwrap();

        let node_blob = node_root.join("hot/blobs").join(&blob_sha[..2]).join(&blob_sha);
        std::fs::create_dir_all(node_blob.parent().unwrap()).unwrap();
        std::fs::write(&node_blob, body).unwrap();

        let sub = svc.dispatch("seat-a", "job.submit", serde_json::json!({"project": "p", "repo": "r", "command": ["true"], "key": "key-hold-input", "input": &manifest_sha, "placement": {"exclude_hosts": ["local", "box-a", "lent-mac"]}})).unwrap();
        let job_id = sub["job"].as_str().unwrap().to_owned();
        let refused = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap_err();
        assert!(refused.code == crate::ErrorCode::Conflict && refused.message.contains(&job_id), "{}", refused.message);
        assert!(node_blob.exists());

        svc.dispatch("root", "admin.principal.add", serde_json::json!({"fleet": "staging", "name": "seat-b"})).unwrap();
        svc.dispatch("root", "admin.grant.add", serde_json::json!({"principal": "seat-b", "project": "p", "capabilities": ["job.read"], "repos": ["r"]})).unwrap();
        let ask = |who: &str, op: &str, sha: &str| svc.dispatch(who, op, serde_json::json!({"project": "p", "repo": "r", "sha256": sha}));
        assert!(ask("seat-c", "input.drop.preview", &manifest_sha).is_err(), "a stranger to the project reads nothing");
        let no_repo = svc.dispatch("seat-b", "input.drop.preview", serde_json::json!({"project": "p", "sha256": &manifest_sha})).unwrap_err();
        assert!(no_repo.message.contains("\"capability\":\"input.read\""), "the command it prints must be one grant.add takes: {}", no_repo.message);
        let held = ask("seat-b", "input.drop.preview", &manifest_sha).unwrap();
        assert!(held["would_drop"] == false && held["why"].as_str().unwrap().contains(&job_id), "{held}");

        svc.dispatch("seat-a", "job.cancel", serde_json::json!({"project": "p", "job": &job_id, "key": "key-cancel-hold"})).unwrap();
        let blob = ask("seat-b", "input.drop.preview", &blob_sha).unwrap();
        assert!(blob["would_drop"] == false && blob["why"].as_str().unwrap().contains(&manifest_sha), "{blob}");
        let free = ask("seat-b", "input.drop.preview", &manifest_sha).unwrap();
        assert!(free["would_drop"] == true && free["found"] == true && free["blobs"] == 1, "{free}");
        assert_eq!(ask("seat-b", "input.drop", &manifest_sha).unwrap_err().code, crate::ErrorCode::Forbidden);
        assert!(node_blob.exists());
        let dropped = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap();
        assert_eq!((&dropped["ok"], &dropped["found"], &dropped["hub"]["manifest_removed"], &dropped["hub"]["blobs_removed"], &dropped["node_blobs_removed"], &dropped["nodes"]["box-a"]["status"]),
            (&serde_json::json!(true), &serde_json::json!(true), &serde_json::json!(true), &serde_json::json!(1), &serde_json::json!(1), &serde_json::json!("ok")));
        assert!(!node_blob.exists());
        // A visited computer takes no staged input: asking it fails, and a failed node keeps the hub copy for good.
        assert_eq!(dropped["nodes"].get("lent-mac"), None, "{dropped}");
        assert_eq!(svc.dispatch("seat-a", "input.have", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap()["manifest"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: secret: if any target node fails/is unreachable during input.drop, the hub manifest must stay intact so
    // retrying input.drop still knows every leaf blob digest and drops them on the node before unlinking the hub copy.
    #[test]
    fn op_input_drop_keeps_hub_manifest_on_node_failure_until_retry_succeeds() {
        let fail_flag = std::env::temp_dir().join(format!("fabd-input-drop-flag-{}", fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())));
        std::fs::write(&fail_flag, "1").unwrap();
        let ssh = format!(
            "#!/bin/sh\nif [ -f '{}' ]; then echo 'node unreachable' >&2; exit 255; fi\nwhile [ $# -gt 0 ]; do case \"$1\" in -o|-F|-p|-i|-l) shift 2;; -*) shift;; *) shift; break;; esac; done\nexec sh -c \"$*\"\n",
            fail_flag.display()
        );
        let (dir, node_root, svc) = input_drop_fixture("retry", &ssh, &[("p", "r")]);

        let body = b"retry-leaf-blob\n";
        let blob_sha = fleetd_infra::crypto::sha256_hex(body);
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({"format": crate::sources::INPUT_MANIFEST_FORMAT, "entries": [["leaf.txt", "file", 0o644, blob_sha, body.len()]]})).unwrap();
        let manifest_sha = fleetd_infra::crypto::sha256_hex(&manifest_bytes);
        svc.dispatch_with_raw("seat-a", "input.manifest", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha, "size": manifest_bytes.len()}), Some(manifest_bytes)).unwrap();
        svc.dispatch_with_raw("seat-a", "input.blobs", serde_json::json!({"project": "p", "repo": "r", "blobs": [[&blob_sha, body.len()]]}), Some(body.to_vec())).unwrap();

        let node_blob = node_root.join("hot/blobs").join(&blob_sha[..2]).join(&blob_sha);
        std::fs::create_dir_all(node_blob.parent().unwrap()).unwrap();
        std::fs::write(&node_blob, body).unwrap();

        // 1. Node errors: hub manifest stays intact, call reports incomplete + kept_for_retry.
        let first = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap();
        assert_eq!(first["nodes"]["box-a"]["status"], serde_json::json!("error"), "{first}");
        assert_eq!(first["complete"], serde_json::json!(false), "{first}");
        assert_eq!(first["hub_kept_for_retry"], serde_json::json!(true), "{first}");
        assert_eq!(first["hub"]["manifest_removed"], serde_json::json!(false), "{first}");
        assert!(node_blob.exists(), "node blob still present while node was down");
        assert_eq!(svc.dispatch("seat-a", "input.have", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap()["manifest"], serde_json::json!(true), "hub manifest must stay for retry");

        // 2. Node returns: retry drops leaf blob on node AND unlinks hub manifest.
        std::fs::remove_file(&fail_flag).unwrap();
        let retry = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap();
        assert_eq!(retry["complete"], serde_json::json!(true), "{retry}");
        assert_eq!(retry["hub_kept_for_retry"], serde_json::json!(false), "{retry}");
        assert_eq!(retry["hub"]["manifest_removed"], serde_json::json!(true), "{retry}");
        assert_eq!(retry["node_blobs_removed"], serde_json::json!(1), "{retry}");
        assert!(!node_blob.exists(), "retry must drop leaf blob on node");
        assert_eq!(svc.dispatch("seat-a", "input.have", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap()["manifest"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: dropping a tar input in project A must never delete the node tar/blob while project B still holds it.
    #[test]
    fn op_input_drop_keeps_shared_tar_on_node_while_another_project_holds_it() {
        let ssh = "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o|-F|-p|-i|-l) shift 2;; -*) shift;; *) shift; break;; esac; done\nexec sh -c \"$*\"\n";
        let (dir, node_root, svc) = input_drop_fixture("shared-tar", ssh, &[("p1", "r1"), ("p2", "r2")]);

        let tar_bytes = b"shared-tar-payload-bytes\n";
        let tar_sha = fleetd_infra::crypto::sha256_hex(tar_bytes);
        svc.dispatch_with_raw("seat-a", "input.put", serde_json::json!({"project": "p1", "repo": "r1", "sha256": &tar_sha, "size": tar_bytes.len()}), Some(tar_bytes.to_vec())).unwrap();
        svc.dispatch_with_raw("seat-a", "input.put", serde_json::json!({"project": "p2", "repo": "r2", "sha256": &tar_sha, "size": tar_bytes.len()}), Some(tar_bytes.to_vec())).unwrap();

        let node_tar = node_root.join("hot/input").join(format!("{tar_sha}.tar"));
        let node_blob = node_root.join("hot/blobs").join(&tar_sha[..2]).join(&tar_sha);
        std::fs::create_dir_all(node_tar.parent().unwrap()).unwrap();
        std::fs::create_dir_all(node_blob.parent().unwrap()).unwrap();
        std::fs::write(&node_tar, tar_bytes).unwrap();
        std::fs::write(&node_blob, tar_bytes).unwrap();

        // Dropping from p1 removes p1's hub copy but MUST leave the node tar/blob intact for p2.
        let drop1 = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p1", "repo": "r1", "sha256": &tar_sha})).unwrap();
        assert_eq!(drop1["hub"]["tar_removed"], serde_json::json!(true), "{drop1}");
        assert_eq!(drop1["node_tars_removed"], serde_json::json!(0), "{drop1}");
        assert_eq!(drop1["node_blobs_removed"], serde_json::json!(0), "{drop1}");
        assert!(node_tar.exists(), "project p2 still holds this tar on node");
        assert!(node_blob.exists(), "project p2 still holds this blob on node");

        // Dropping from p2 (last holder) removes both p2's hub copy and the node tar/blob.
        let drop2 = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p2", "repo": "r2", "sha256": &tar_sha})).unwrap();
        assert_eq!(drop2["hub"]["tar_removed"], serde_json::json!(true), "{drop2}");
        assert_eq!(drop2["node_tars_removed"], serde_json::json!(1), "{drop2}");
        assert!(!node_tar.exists());
        assert!(!node_blob.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: secret: a --host subset drop must never unlink the hub manifest while other nodes still hold leaf blobs;
    // a subsequent full input.drop must still see the hub manifest, clear remaining nodes, and then unlink the hub copy.
    #[test]
    fn op_input_drop_host_scoped_keeps_hub_manifest_until_full_drop() {
        let ssh = "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -o|-F|-p|-i|-l) shift 2;; -*) shift;; *) shift; break;; esac; done\nexec sh -c \"$*\"\n";
        let (dir, node_a, svc) = input_drop_fixture("host-scoped", ssh, &[("p", "r")]);
        let node_b = dir.join("node-root-b");
        std::fs::create_dir_all(&node_b).unwrap();
        svc.dispatch("root", "node.register", serde_json::json!({"host": "box-b", "executor": "nodes", "total_cores": 4, "node_root": node_b.to_string_lossy()})).unwrap();

        let body = b"host-scoped-leaf\n";
        let blob_sha = fleetd_infra::crypto::sha256_hex(body);
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({"format": crate::sources::INPUT_MANIFEST_FORMAT, "entries": [["f.txt", "file", 0o644, blob_sha, body.len()]]})).unwrap();
        let manifest_sha = fleetd_infra::crypto::sha256_hex(&manifest_bytes);
        svc.dispatch_with_raw("seat-a", "input.manifest", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha, "size": manifest_bytes.len()}), Some(manifest_bytes)).unwrap();
        svc.dispatch_with_raw("seat-a", "input.blobs", serde_json::json!({"project": "p", "repo": "r", "blobs": [[&blob_sha, body.len()]]}), Some(body.to_vec())).unwrap();

        let (blob_a, blob_b) = (node_a.join("hot/blobs").join(&blob_sha[..2]).join(&blob_sha), node_b.join("hot/blobs").join(&blob_sha[..2]).join(&blob_sha));
        for b in [&blob_a, &blob_b] { std::fs::create_dir_all(b.parent().unwrap()).unwrap(); std::fs::write(b, body).unwrap(); }

        // 1. Host-scoped drop on box-a drops box-a's blob, succeeds (complete=true), and KEEPS hub manifest + box-b.
        let one = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha, "host": "box-a"})).unwrap();
        assert_eq!((&one["complete"], &one["hub_kept_host_scoped"], &one["hub"]["manifest_removed"], &one["node_blobs_removed"]),
            (&serde_json::json!(true), &serde_json::json!(true), &serde_json::json!(false), &serde_json::json!(1)), "{one}");
        assert!(!blob_a.exists() && blob_b.exists(), "only box-a should be dropped on --host box-a");
        assert_eq!(svc.dispatch("seat-a", "input.have", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap()["manifest"], serde_json::json!(true), "hub manifest must stay after --host drop");

        // 2. Full drop clears box-b and then unlinks hub manifest.
        let all = svc.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap();
        assert_eq!((&all["complete"], &all["hub_kept_host_scoped"], &all["hub"]["manifest_removed"], &all["node_blobs_removed"]),
            (&serde_json::json!(true), &serde_json::json!(false), &serde_json::json!(true), &serde_json::json!(1)), "{all}");
        assert!(!blob_b.exists());
        assert_eq!(svc.dispatch("seat-a", "input.have", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha})).unwrap()["manifest"], serde_json::json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: concurrent job.submit referencing an input while remote node drop is in flight must be refused
    // (closing the TOCTOU window between plan and node drop), and must succeed again once the drop guard releases.
    #[test]
    fn op_input_drop_blocks_concurrent_job_submit_while_node_drop_in_flight() {
        let nonce = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let (started, release) = (std::env::temp_dir().join(format!("fabd-drop-start-{nonce}.fifo")), std::env::temp_dir().join(format!("fabd-drop-rel-{nonce}.fifo")));
        assert!(std::process::Command::new("mkfifo").arg(&started).status().unwrap().success());
        assert!(std::process::Command::new("mkfifo").arg(&release).status().unwrap().success());
        struct ReleaseOnDrop(std::path::PathBuf, std::path::PathBuf, bool);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                if !self.2 { let _ = std::fs::write(&self.1, "go\n"); }
                let _ = std::fs::remove_file(&self.0);
                let _ = std::fs::remove_file(&self.1);
            }
        }
        let mut fifo_guard = ReleaseOnDrop(started.clone(), release.clone(), false);
        let ssh = format!(
            "#!/bin/sh\nprintf 'ready\\n' > '{}'\nIFS= read -r _ < '{}'\necho 'paused drop aborted' >&2; exit 255\n",
            started.display(), release.display()
        );
        let (dir, node_root, svc) = input_drop_fixture("race", &ssh, &[("p", "r")]);
        let svc = std::sync::Arc::new(svc);

        let body = b"race-leaf-blob\n";
        let blob_sha = fleetd_infra::crypto::sha256_hex(body);
        let manifest_bytes = serde_json::to_vec(&serde_json::json!({"format": crate::sources::INPUT_MANIFEST_FORMAT, "entries": [["r.txt", "file", 0o644, blob_sha, body.len()]]})).unwrap();
        let manifest_sha = fleetd_infra::crypto::sha256_hex(&manifest_bytes);
        svc.dispatch_with_raw("seat-a", "input.manifest", serde_json::json!({"project": "p", "repo": "r", "sha256": &manifest_sha, "size": manifest_bytes.len()}), Some(manifest_bytes)).unwrap();
        svc.dispatch_with_raw("seat-a", "input.blobs", serde_json::json!({"project": "p", "repo": "r", "blobs": [[&blob_sha, body.len()]]}), Some(body.to_vec())).unwrap();
        let node_blob = node_root.join("hot/blobs").join(&blob_sha[..2]).join(&blob_sha);
        std::fs::create_dir_all(node_blob.parent().unwrap()).unwrap();
        std::fs::write(&node_blob, body).unwrap();

        let (svc_bg, m_bg) = (std::sync::Arc::clone(&svc), manifest_sha.clone());
        let drop_thread = std::thread::spawn(move || {
            svc_bg.dispatch("seat-a", "input.drop", serde_json::json!({"project": "p", "repo": "r", "sha256": m_bg})).unwrap()
        });
        assert_eq!(std::fs::read_to_string(&started).unwrap().trim(), "ready");

        // While node drop is in flight, job.submit referencing the input MUST be refused with Conflict.
        let submit_err = svc.dispatch("seat-a", "job.submit", serde_json::json!({"project": "p", "repo": "r", "command": ["true"], "key": "key-race-during", "input": &manifest_sha, "placement": {"exclude_hosts": ["local", "box-a"]}}))
            .expect_err("job.submit must be refused while input.drop is in flight");
        assert_eq!(submit_err.code, crate::ErrorCode::Conflict, "{submit_err}");
        assert!(submit_err.message.contains("being dropped"), "{}", submit_err.message);

        // Release node drop (exits 255 -> incomplete, hub copy kept, RAII drop guard released).
        std::fs::write(&release, "go\n").unwrap();
        fifo_guard.2 = true;
        let dropped = drop_thread.join().unwrap();
        assert_eq!(dropped["hub_kept_for_retry"], serde_json::json!(true), "{dropped}");

        // Once drop guard releases, submitting a job with that kept input succeeds again.
        let sub = svc.dispatch("seat-a", "job.submit", serde_json::json!({"project": "p", "repo": "r", "command": ["true"], "key": "key-race-after", "input": &manifest_sha, "placement": {"exclude_hosts": ["local", "box-a"]}})).unwrap();
        assert!(sub["job"].as_str().is_some(), "{sub}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
